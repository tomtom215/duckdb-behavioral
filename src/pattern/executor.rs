// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! Pattern executor for sequence matching.
//!
//! Executes compiled patterns against sorted event streams. Common shapes
//! (`(?1)(?2)`, `(?1).*(?2)`) use linear fast paths (Shift-And bit-parallelism
//! for adjacent conditions up to 1,024 steps; single-pass counter for
//! wildcard-separated conditions); every other pattern goes through a
//! feasibility-then-greedy matcher (described below) that runs in O(s · n)
//! worst-case time for `n` events and `s` pattern steps.
//!
//! # Semantics
//!
//! The matcher reproduces, result for result, the lazy depth-first search the
//! extension used before (kept as a test oracle in `reference_nfa`):
//!
//! - A pattern is a list of event-consuming steps (`(?N)`, `.`) separated by
//!   *gaps* of non-consuming steps (`.*`, `(?t op N)`).
//! - `.*` skips any number of events.
//! - A time constraint is measured from the event consumed by the last
//!   `(?N)` or `.` (the gap's *anchor*), in whole seconds (the microsecond
//!   gap floored). It passes at an event where the comparison holds, and may
//!   skip events while it could still (or again) hold: `>=`, `>`, `!=`
//!   always skip; `<=`, `<` skip only while satisfied; `==` skips while the
//!   elapsed time is at most `N`. At the end of the events, `<=`, `<` and
//!   `>= 0` pass vacuously.
//! - `sequence_match`: does any start position admit a full match.
//! - `sequence_count`: from the first position that admits a match, take the
//!   match the lazy search finds first, resume at the position after it
//!   (which, after a trailing gate, can be past the last consumed event), and
//!   repeat.
//! - `sequence_match_events`: the condition timestamps of the first full
//!   match; if none exists, of the first-explored chain reaching the furthest
//!   `(?N)` step.
//!
//! "The match the lazy search finds first" is the lexicographically smallest
//! vector of positions. Because every gap step reaches a superset of
//! positions from an earlier position (for the same anchor), that vector's
//! consumed positions are exactly those a greedy walk picks when it always
//! takes the earliest position from which the rest of the pattern can still
//! complete. The matcher normalizes redundant gap gates, computes feasibility
//! with monotonic two-pointer gate cursors in O(s · n) time (using only two
//! rolling bitsets for `sequence_match`), and walks forward greedily.

use crate::common::event::{Event, MAX_EVENT_CONDITIONS};
use crate::common::timestamp::{MICROS_PER_SECOND, NANOS_PER_SECOND, TimestampUnit};
use crate::pattern::parser::{CompiledPattern, PatternError, PatternStep, TimeOp};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::{Mutex, OnceLock};

/// Ticks per second for microsecond timestamps (const generic parameter).
const MICROS_PER_SEC: u64 = MICROS_PER_SECOND.cast_unsigned();
/// Ticks per second for nanosecond timestamps (const generic parameter).
const NANOS_PER_SEC: u64 = NANOS_PER_SECOND.cast_unsigned();

/// Maximum number of 64-bit words in the stack-allocated Shift-And state
/// (16 words = 1,024 steps, matching `MAX_PATTERN_STEPS`).
const MAX_SHIFT_AND_WORDS: usize = 16;
/// Maximum step count handled by the Shift-And fast path.
const MAX_SHIFT_AND_STEPS: usize = MAX_SHIFT_AND_WORDS * 64;

/// Result of executing a pattern against an event stream.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MatchResult {
    /// Whether any full match was found.
    pub matched: bool,
    /// Number of non-overlapping full matches found.
    pub count: usize,
}

/// Executes a compiled pattern against a sorted microsecond event stream.
///
/// Convenience wrapper around [`execute_pattern_with_unit`] using
/// [`TimestampUnit::Micros`].
///
/// # Errors
///
/// Returns a [`PatternError`] if the general matcher cannot allocate its
/// working memory (two rolling bitsets plus one `u32` index per event for
/// `sequence_match`, or one bit per event per `(?N)`/`.` step for
/// `sequence_count`); the fast paths need none.
pub fn execute_pattern(
    pattern: &CompiledPattern,
    events: &[Event],
    count_all: bool,
) -> Result<MatchResult, PatternError> {
    execute_pattern_with_unit(pattern, events, count_all, TimestampUnit::Micros)
}

/// Pre-classified and pre-normalized pattern plan built once per distinct SQL
/// pattern string (instead of re-classifying and re-normalizing on every group).
#[derive(Debug, Clone)]
enum PreparedPlan {
    Empty,
    /// Only `.*` steps: matches any sequence (including empty) on `sequence_match`.
    AnyOnly,
    /// Adjacent `(?N)` conditions (`<= MAX_SHIFT_AND_STEPS`), pre-extracted.
    Adjacent(smallvec::SmallVec<[usize; 16]>),
    /// Wildcard-separated `(?N)` conditions (`(?1).*(?2)...`), pre-extracted.
    Wildcard(smallvec::SmallVec<[usize; 16]>),
    /// Pre-normalized general matcher plan (consumers + normalized gaps).
    Complex(Plan),
}

/// Maximum number of short SQL patterns interned into the lock-free-on-read
/// process-wide table (`slot` IDs `1..=256`).
pub(crate) const MAX_INTERNED_PATTERNS: usize = 256;

/// Maximum byte length of a pattern eligible for process-wide interning.
pub(crate) const MAX_INTERNED_PATTERN_BYTES: usize = 128;

/// One immutable entry in the process-wide interned pattern table.
#[derive(Debug)]
pub(crate) struct InternedPattern {
    pub(crate) text: Box<str>,
    pub(crate) prepared: PreparedPattern,
}

static INTERNED_SLOTS: [OnceLock<InternedPattern>; MAX_INTERNED_PATTERNS] =
    [const { OnceLock::new() }; MAX_INTERNED_PATTERNS];
static INTERN_WRITE_LOCK: Mutex<usize> = Mutex::new(0);

/// Returns the interned entry for `slot` (`1..=256`) using a single acquire
/// load (zero locks, zero atomic RMWs).
#[inline]
pub(crate) fn get_interned_pattern(slot: u16) -> Option<&'static InternedPattern> {
    let idx = usize::from(slot).checked_sub(1)?;
    INTERNED_SLOTS.get(idx)?.get()
}

/// Interns a short pattern (`<= 128 B`) into the process-wide table, returning
/// its 1-based `slot` ID (`1..=256`) and static entry if the table has room (or
/// if the pattern was already interned). Returns `None` for patterns longer
/// than 128 bytes or once all 256 slots are full, in which case callers fall
/// back cleanly to `Arc<PreparedPattern>`.
pub(crate) fn intern_pattern(
    text: &str,
    compiled: &CompiledPattern,
) -> Option<(u16, &'static InternedPattern)> {
    if text.len() > MAX_INTERNED_PATTERN_BYTES {
        return None;
    }
    let mut next = INTERN_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (idx, cell) in INTERNED_SLOTS.iter().take(*next).enumerate() {
        if let Some(entry) = cell.get()
            && &*entry.text == text
        {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "idx < MAX_INTERNED_PATTERNS (256), so idx + 1 fits in u16"
            )]
            let slot = (idx + 1) as u16;
            return Some((slot, entry));
        }
    }
    let idx = *next;
    if idx >= MAX_INTERNED_PATTERNS {
        return None;
    }
    let entry = InternedPattern {
        text: text.into(),
        prepared: PreparedPattern::new(compiled),
    };
    let stored = INTERNED_SLOTS[idx].get_or_init(|| entry);
    *next = idx + 1;
    drop(next);
    #[allow(
        clippy::cast_possible_truncation,
        reason = "idx < MAX_INTERNED_PATTERNS (256), so idx + 1 fits in u16"
    )]
    let slot = (idx + 1) as u16;
    Some((slot, stored))
}

/// Immutable, pre-normalized execution form of a [`CompiledPattern`].
///
/// Built once per distinct pattern string and shared across groups via an
/// interned slot ID (or `Arc` fallback), eliminating per-group pattern
/// classification, condition extraction, and `Plan::new` / `GapNormalizer`
/// heap allocations. Also precomputes `required_mask`, `first_cond_bit`, and
/// `min_events` for O(1) impossible-group rejection before sorting.
#[derive(Debug, Clone)]
pub(crate) struct PreparedPattern {
    plan: PreparedPlan,
    /// Bitmask of all `(?N)` condition bits (`0..32`) required for a full match.
    required_mask: u32,
    /// Bit `1 << idx` of the first consuming step if it is `(?N)` (`idx < 32`),
    /// or `0` if the pattern starts with `.`, has no conditions, or is OOB.
    first_cond_bit: u32,
    /// Minimum number of events needed for a full match (count of `(?N)` + `.`).
    min_events: usize,
    /// True if any step references a condition index `>= 32` (never satisfiable).
    has_oob_condition: bool,
}

impl PreparedPattern {
    /// Compiles a [`CompiledPattern`] into its ready-to-execute plan.
    pub(crate) fn new(pattern: &CompiledPattern) -> Self {
        let mut required_mask = 0u32;
        let mut first_cond_bit = 0u32;
        let mut seen_first_consumer = false;
        let mut min_events = 0usize;
        let mut has_oob_condition = false;
        for step in &pattern.steps {
            match *step {
                PatternStep::Condition(idx) => {
                    min_events += 1;
                    if idx < MAX_EVENT_CONDITIONS {
                        let bit = 1u32 << idx;
                        required_mask |= bit;
                        if !seen_first_consumer {
                            first_cond_bit = bit;
                        }
                    } else {
                        has_oob_condition = true;
                    }
                    seen_first_consumer = true;
                }
                PatternStep::OneEvent => {
                    min_events += 1;
                    seen_first_consumer = true;
                }
                PatternStep::AnyEvents | PatternStep::TimeConstraint(_, _) => {}
            }
        }
        if pattern.steps.is_empty() {
            return Self {
                plan: PreparedPlan::Empty,
                required_mask,
                first_cond_bit,
                min_events,
                has_oob_condition,
            };
        }
        if pattern
            .steps
            .iter()
            .all(|step| matches!(step, PatternStep::AnyEvents))
        {
            return Self {
                plan: PreparedPlan::AnyOnly,
                required_mask,
                first_cond_bit,
                min_events,
                has_oob_condition,
            };
        }
        let plan = match classify_pattern(pattern) {
            PatternShape::AdjacentConditions if pattern.steps.len() <= MAX_SHIFT_AND_STEPS => {
                PreparedPlan::Adjacent(extract_conditions(pattern))
            }
            PatternShape::WildcardSeparated => PreparedPlan::Wildcard(extract_conditions(pattern)),
            PatternShape::AdjacentConditions | PatternShape::Complex => {
                PreparedPlan::Complex(Plan::new(pattern))
            }
        };
        Self {
            plan,
            required_mask,
            first_cond_bit,
            min_events,
            has_oob_condition,
        }
    }

    /// Returns `Some(MatchResult)` in O(1) without sorting when the pattern
    /// result is already determined by `seen_conditions` and `event_len` alone.
    #[inline]
    pub(crate) const fn fast_short_circuit(
        &self,
        seen_conditions: u32,
        event_len: usize,
        count_all: bool,
    ) -> Option<MatchResult> {
        match self.plan {
            PreparedPlan::Empty => Some(MatchResult {
                matched: false,
                count: 0,
            }),
            PreparedPlan::AnyOnly => Some(MatchResult {
                matched: true,
                count: if event_len == 0 {
                    0
                } else if count_all {
                    event_len
                } else {
                    1
                },
            }),
            PreparedPlan::Adjacent(_) | PreparedPlan::Wildcard(_) | PreparedPlan::Complex(_) => {
                if event_len == 0
                    || self.has_oob_condition
                    || event_len < self.min_events
                    || (seen_conditions & self.required_mask) != self.required_mask
                {
                    Some(MatchResult {
                        matched: false,
                        count: 0,
                    })
                } else {
                    None
                }
            }
        }
    }

    /// Returns `true` when `sequence_match_events` is guaranteed to return an
    /// empty list without sorting `events`.
    #[inline]
    pub(crate) const fn events_guaranteed_empty(
        &self,
        seen_conditions: u32,
        event_len: usize,
    ) -> bool {
        if event_len == 0 {
            return true;
        }
        match self.plan {
            PreparedPlan::Empty | PreparedPlan::AnyOnly => true,
            PreparedPlan::Adjacent(_) | PreparedPlan::Wildcard(_) | PreparedPlan::Complex(_) => {
                self.first_cond_bit != 0 && (seen_conditions & self.first_cond_bit) == 0
            }
        }
    }
}

fn extract_conditions(pattern: &CompiledPattern) -> smallvec::SmallVec<[usize; 16]> {
    pattern
        .steps
        .iter()
        .filter_map(|step| match step {
            PatternStep::Condition(idx) => Some(*idx),
            _ => None,
        })
        .collect()
}

/// Executes a pre-normalized [`PreparedPattern`] against a sorted event stream
/// in `unit` ticks.
pub(crate) fn execute_prepared_with_unit(
    prepared: &PreparedPattern,
    events: &[Event],
    count_all: bool,
    unit: TimestampUnit,
) -> Result<MatchResult, PatternError> {
    match &prepared.plan {
        PreparedPlan::Empty => Ok(MatchResult {
            matched: false,
            count: 0,
        }),
        PreparedPlan::AnyOnly => Ok(MatchResult {
            matched: true,
            count: if events.is_empty() {
                0
            } else if count_all {
                events.len()
            } else {
                1
            },
        }),
        PreparedPlan::Adjacent(conds) => {
            if events.is_empty() {
                return Ok(MatchResult {
                    matched: false,
                    count: 0,
                });
            }
            Ok(fast_adjacent(events, conds, count_all))
        }
        PreparedPlan::Wildcard(conds) => {
            if events.is_empty() {
                return Ok(MatchResult {
                    matched: false,
                    count: 0,
                });
            }
            Ok(fast_wildcard(events, conds, count_all))
        }
        PreparedPlan::Complex(plan) => {
            if events.is_empty() {
                return Ok(MatchResult {
                    matched: false,
                    count: 0,
                });
            }
            match unit {
                TimestampUnit::Micros => {
                    Matcher::<MICROS_PER_SEC>::new(plan, events).execute(count_all)
                }
                TimestampUnit::Nanos => {
                    Matcher::<NANOS_PER_SEC>::new(plan, events).execute(count_all)
                }
            }
        }
    }
}

/// Executes a pre-normalized [`PreparedPattern`] for `sequence_match_events`,
/// writing the matched condition timestamps into `out` (reusing its capacity).
pub(crate) fn execute_prepared_events_into(
    prepared: &PreparedPattern,
    events: &[Event],
    unit: TimestampUnit,
    out: &mut Vec<i64>,
) -> Result<(), PatternError> {
    out.clear();
    if events.is_empty() {
        return Ok(());
    }
    match &prepared.plan {
        PreparedPlan::Empty | PreparedPlan::AnyOnly => Ok(()),
        PreparedPlan::Adjacent(conds) => {
            fast_adjacent_events_into(events, conds, out);
            Ok(())
        }
        PreparedPlan::Wildcard(conds) => {
            fast_wildcard_events_into(events, conds, out);
            Ok(())
        }
        PreparedPlan::Complex(plan) => match unit {
            TimestampUnit::Micros => {
                Matcher::<MICROS_PER_SEC>::new(plan, events).execute_events_into(out)
            }
            TimestampUnit::Nanos => {
                Matcher::<NANOS_PER_SEC>::new(plan, events).execute_events_into(out)
            }
        },
    }
}

/// Executes a compiled pattern against a sorted event stream in `unit` ticks.
///
/// Events must be sorted by timestamp (ascending) before calling this function.
///
/// For `sequence_match` semantics (`count_all == false`): reports whether
/// one match exists. For `sequence_count` semantics: counts all
/// non-overlapping matches.
///
/// # Algorithm
///
/// - **Adjacent conditions only** (`(?1)(?2)(?3)`, up to 1,024 steps):
///   bit-parallel Shift-And over condition bitmasks, O(n · ceil(k / 64))
///   worst-case time and O(1) heap space.
/// - **Wildcard-separated conditions** (`(?1).*(?2).*(?3)`): O(n) single-pass
///   linear scan with a step counter.
/// - **Everything else** (time constraints, `.`, mixed shapes): the
///   feasibility-then-greedy matcher with normalized gaps and monotonic
///   two-pointer gate cursors, O(s · n) worst-case time for `s` steps.
///   Monomorphized over `TICKS_PER_SEC` (`1_000_000` or `1_000_000_000`) so
///   whole-second division compiles to a constant multiply-shift on both units.
///
/// # Errors
///
/// Returns a [`PatternError`] if the general matcher cannot allocate its
/// working memory.
pub fn execute_pattern_with_unit(
    pattern: &CompiledPattern,
    events: &[Event],
    count_all: bool,
    unit: TimestampUnit,
) -> Result<MatchResult, PatternError> {
    if pattern.steps.is_empty() {
        return Ok(MatchResult {
            matched: false,
            count: 0,
        });
    }
    if events.is_empty() {
        // No event can fill a `(?N)` or `.` step, but `.*` alone still matches
        // the empty sequence, as in ClickHouse's `sequenceMatch('.*')`. There
        // is nothing to count, so the count stays 0 in both engines.
        let matches_empty = pattern
            .steps
            .iter()
            .all(|step| matches!(step, PatternStep::AnyEvents));
        return Ok(MatchResult {
            matched: matches_empty,
            count: 0,
        });
    }

    match classify_pattern(pattern) {
        PatternShape::AdjacentConditions if pattern.steps.len() <= MAX_SHIFT_AND_STEPS => {
            Ok(with_conditions(pattern, |conds| {
                fast_adjacent(events, conds, count_all)
            }))
        }
        PatternShape::WildcardSeparated => Ok(with_conditions(pattern, |conds| {
            fast_wildcard(events, conds, count_all)
        })),
        PatternShape::AdjacentConditions | PatternShape::Complex => {
            let plan = Plan::new(pattern);
            match unit {
                TimestampUnit::Micros => {
                    Matcher::<MICROS_PER_SEC>::new(&plan, events).execute(count_all)
                }
                TimestampUnit::Nanos => {
                    Matcher::<NANOS_PER_SEC>::new(&plan, events).execute(count_all)
                }
            }
        }
    }
}

/// Executes a compiled pattern against a sorted microsecond event stream and
/// returns matched condition timestamps.
///
/// Convenience wrapper around [`execute_pattern_events_with_unit`] using
/// [`TimestampUnit::Micros`].
///
/// # Errors
///
/// Returns a [`PatternError`] if the general matcher cannot allocate its
/// working memory.
pub fn execute_pattern_events(
    pattern: &CompiledPattern,
    events: &[Event],
) -> Result<Vec<i64>, PatternError> {
    execute_pattern_events_with_unit(pattern, events, TimestampUnit::Micros)
}

/// Executes a compiled pattern against a sorted event stream in `unit` ticks
/// and returns matched condition timestamps (in the same `unit`).
///
/// Returns the timestamps of the `(?N)` condition steps (not `.`, `.*`, or
/// time constraints) of the first full match. If the pattern never matches,
/// returns those of the first chain reaching the furthest `(?N)` step
/// (`ClickHouse`'s "longest chain"), or an empty vector when no `(?N)` step
/// is ever reached. Events must be sorted by timestamp (ascending).
///
/// # Errors
///
/// Returns a [`PatternError`] if the general matcher cannot allocate its
/// working memory.
pub fn execute_pattern_events_with_unit(
    pattern: &CompiledPattern,
    events: &[Event],
    unit: TimestampUnit,
) -> Result<Vec<i64>, PatternError> {
    if events.is_empty() || pattern.steps.is_empty() {
        return Ok(Vec::new());
    }
    match classify_pattern(pattern) {
        PatternShape::AdjacentConditions if pattern.steps.len() <= MAX_SHIFT_AND_STEPS => {
            return Ok(with_conditions(pattern, |conds| {
                fast_adjacent_events(events, conds)
            }));
        }
        PatternShape::WildcardSeparated => {
            return Ok(with_conditions(pattern, |conds| {
                fast_wildcard_events(events, conds)
            }));
        }
        PatternShape::AdjacentConditions | PatternShape::Complex => {}
    }
    let plan = Plan::new(pattern);
    let mut out = Vec::new();
    match unit {
        TimestampUnit::Micros => {
            Matcher::<MICROS_PER_SEC>::new(&plan, events).execute_events_into(&mut out)?;
        }
        TimestampUnit::Nanos => {
            Matcher::<NANOS_PER_SEC>::new(&plan, events).execute_events_into(&mut out)?;
        }
    }
    Ok(out)
}

/// Pattern shape classification for fast-path dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatternShape {
    /// All steps are `Condition` — adjacent matching required.
    AdjacentConditions,
    /// Conditions separated by `.*` — greedy forward scan.
    WildcardSeparated,
    /// Requires the general matcher (time constraints, `.`, mixed shapes).
    Complex,
}

/// Classifies a compiled pattern into a fast-path shape, without allocating
/// (it runs once per group).
///
/// Returns `AdjacentConditions` if all steps are `Condition` (no wildcards).
/// Returns `WildcardSeparated` if the pattern mixes `Condition` and
/// `AnyEvents` steps with no two conditions adjacent (e.g.,
/// `(?1).*(?2).*(?3)`). Returns `Complex` for patterns with time
/// constraints, `.` (`OneEvent`), or other structures.
fn classify_pattern(pattern: &CompiledPattern) -> PatternShape {
    let mut has_condition = false;
    let mut has_any_events = false;
    for step in &pattern.steps {
        match step {
            PatternStep::Condition(_) => has_condition = true,
            PatternStep::AnyEvents => has_any_events = true,
            PatternStep::OneEvent | PatternStep::TimeConstraint(_, _) => {
                return PatternShape::Complex;
            }
        }
    }
    if !has_condition {
        return PatternShape::Complex;
    }
    if !has_any_events {
        return PatternShape::AdjacentConditions;
    }
    // Only valid when no two conditions are adjacent: `(?1)(?2).*(?3)`
    // requires `(?2)` on the event right after `(?1)`, which the
    // step-counter scan cannot express.
    let adjacent_conditions = pattern.steps.windows(2).any(|w| {
        matches!(w[0], PatternStep::Condition(_)) && matches!(w[1], PatternStep::Condition(_))
    });
    if adjacent_conditions {
        PatternShape::Complex
    } else {
        PatternShape::WildcardSeparated
    }
}

/// Calls `f` with the pattern's condition indices in order, from a stack
/// buffer when there are at most 32 (no per-group allocation).
fn with_conditions<R>(pattern: &CompiledPattern, f: impl FnOnce(&[usize]) -> R) -> R {
    let conditions = pattern.steps.iter().filter_map(|step| match step {
        PatternStep::Condition(idx) => Some(*idx),
        _ => None,
    });
    let mut buffer = [0usize; 32];
    let mut len = 0;
    for idx in conditions.clone() {
        if len == buffer.len() {
            return f(&conditions.collect::<Vec<_>>());
        }
        buffer[len] = idx;
        len += 1;
    }
    f(&buffer[..len])
}

/// Fast path for adjacent-condition patterns like `(?1)(?2)(?3)` (`k <= 1024`).
///
/// Uses Baeza-Yates–Gonnet Shift-And bit-parallelism over event condition
/// bitmasks: O(n) for `k <= 64` (register-sized bitset) and
/// O(n · ceil(k / 64)) for `64 < k <= 1024`, immune to late-mismatch
/// quadratic blowup.
fn fast_adjacent(events: &[Event], conditions: &[usize], count_all: bool) -> MatchResult {
    let k = conditions.len();
    if events.len() < k {
        return MatchResult {
            matched: false,
            count: 0,
        };
    }
    if k <= 64 {
        fast_adjacent_single_word(events, conditions, count_all)
    } else {
        fast_adjacent_multi_word(events, conditions, count_all)
    }
}

fn fast_adjacent_single_word(
    events: &[Event],
    conditions: &[usize],
    count_all: bool,
) -> MatchResult {
    let k = conditions.len();
    let mut table = [0u64; MAX_EVENT_CONDITIONS];
    let mut used_mask = 0u32;
    for (j, &cond_idx) in conditions.iter().enumerate() {
        if cond_idx < MAX_EVENT_CONDITIONS {
            table[cond_idx] |= 1u64 << j;
            used_mask |= 1u32 << cond_idx;
        }
    }
    let accept = 1u64 << (k - 1);
    let mut state = 0u64;
    let mut total = 0usize;
    for event in events {
        let mut m = event.conditions & used_mask;
        let mut hit = 0u64;
        while m != 0 {
            hit |= table[m.trailing_zeros() as usize];
            m &= m - 1;
        }
        state = ((state << 1) | 1) & hit;
        if (state & accept) != 0 {
            total += 1;
            if !count_all {
                return MatchResult {
                    matched: true,
                    count: 1,
                };
            }
            // Non-overlapping: every full match has fixed length `k`, so
            // clearing all partial prefixes resumes strictly after this event.
            state = 0;
        }
    }
    MatchResult {
        matched: total > 0,
        count: total,
    }
}

fn fast_adjacent_multi_word(
    events: &[Event],
    conditions: &[usize],
    count_all: bool,
) -> MatchResult {
    let k = conditions.len();
    let words = k.div_ceil(64);
    let mut table = [[0u64; MAX_SHIFT_AND_WORDS]; MAX_EVENT_CONDITIONS];
    let mut used_mask = 0u32;
    for (j, &cond_idx) in conditions.iter().enumerate() {
        if cond_idx < MAX_EVENT_CONDITIONS {
            table[cond_idx][j / 64] |= 1u64 << (j % 64);
            used_mask |= 1u32 << cond_idx;
        }
    }
    let accept_word = (k - 1) / 64;
    let accept_bit = 1u64 << ((k - 1) % 64);
    let mut state = [0u64; MAX_SHIFT_AND_WORDS];
    let mut hit_buf = [0u64; MAX_SHIFT_AND_WORDS];
    let mut total = 0usize;

    for event in events {
        let mut m = event.conditions & used_mask;
        if m == 0 {
            state[..words].fill(0);
            continue;
        }
        let first = m.trailing_zeros() as usize;
        m &= m - 1;
        let hit: &[u64] = if m == 0 {
            &table[first][..words]
        } else {
            hit_buf[..words].copy_from_slice(&table[first][..words]);
            while m != 0 {
                let row = &table[m.trailing_zeros() as usize];
                for (dst, &src) in hit_buf[..words].iter_mut().zip(&row[..words]) {
                    *dst |= src;
                }
                m &= m - 1;
            }
            &hit_buf[..words]
        };

        let mut carry = 1u64;
        for (slot, &h) in state[..words].iter_mut().zip(hit) {
            let next_carry = *slot >> 63;
            *slot = ((*slot << 1) | carry) & h;
            carry = next_carry;
        }
        if (state[accept_word] & accept_bit) != 0 {
            total += 1;
            if !count_all {
                return MatchResult {
                    matched: true,
                    count: 1,
                };
            }
            state[..words].fill(0);
        }
    }

    MatchResult {
        matched: total > 0,
        count: total,
    }
}

/// Event-collecting Shift-And fast path for adjacent-condition patterns
/// (`k <= 1024`).
///
/// Tracks the earliest occurrence of the longest prefix reached. Because every
/// chain of length `L` is contiguous (`events[end + 1 - L ..= end]`),
/// updating `(best_len, best_end)` strictly on `cur_len > best_len` yields the
/// first full match when one exists, or the lexicographically earliest chain
/// reaching the furthest step otherwise.
fn fast_adjacent_events_into(events: &[Event], conditions: &[usize], out: &mut Vec<i64>) {
    out.clear();
    let (best_len, best_end) = if conditions.len() <= 64 {
        fast_adjacent_events_single_word(events, conditions)
    } else {
        fast_adjacent_events_multi_word(events, conditions)
    };
    if best_len == 0 {
        return;
    }
    let start = best_end + 1 - best_len;
    out.extend(events[start..=best_end].iter().map(|e| e.timestamp_us));
}

fn fast_adjacent_events(events: &[Event], conditions: &[usize]) -> Vec<i64> {
    let mut out = Vec::new();
    fast_adjacent_events_into(events, conditions, &mut out);
    out
}

fn fast_adjacent_events_single_word(events: &[Event], conditions: &[usize]) -> (usize, usize) {
    let k = conditions.len();
    let mut table = [0u64; MAX_EVENT_CONDITIONS];
    let mut used_mask = 0u32;
    for (j, &cond_idx) in conditions.iter().enumerate() {
        if cond_idx < MAX_EVENT_CONDITIONS {
            table[cond_idx] |= 1u64 << j;
            used_mask |= 1u32 << cond_idx;
        }
    }
    let mut state = 0u64;
    let mut best_len = 0usize;
    let mut best_end = 0usize;
    for (i, event) in events.iter().enumerate() {
        let mut m = event.conditions & used_mask;
        let mut hit = 0u64;
        while m != 0 {
            hit |= table[m.trailing_zeros() as usize];
            m &= m - 1;
        }
        state = ((state << 1) | 1) & hit;
        if state != 0 {
            let cur_len = 64 - state.leading_zeros() as usize;
            if cur_len > best_len {
                best_len = cur_len;
                best_end = i;
                if best_len == k {
                    break;
                }
            }
        }
    }
    (best_len, best_end)
}

fn fast_adjacent_events_multi_word(events: &[Event], conditions: &[usize]) -> (usize, usize) {
    let k = conditions.len();
    let words = k.div_ceil(64);
    let mut table = [[0u64; MAX_SHIFT_AND_WORDS]; MAX_EVENT_CONDITIONS];
    let mut used_mask = 0u32;
    for (j, &cond_idx) in conditions.iter().enumerate() {
        if cond_idx < MAX_EVENT_CONDITIONS {
            table[cond_idx][j / 64] |= 1u64 << (j % 64);
            used_mask |= 1u32 << cond_idx;
        }
    }
    let mut state = [0u64; MAX_SHIFT_AND_WORDS];
    let mut hit_buf = [0u64; MAX_SHIFT_AND_WORDS];
    let mut best_len = 0usize;
    let mut best_end = 0usize;

    for (i, event) in events.iter().enumerate() {
        let mut m = event.conditions & used_mask;
        if m == 0 {
            state[..words].fill(0);
            continue;
        }
        let first = m.trailing_zeros() as usize;
        m &= m - 1;
        let hit: &[u64] = if m == 0 {
            &table[first][..words]
        } else {
            hit_buf[..words].copy_from_slice(&table[first][..words]);
            while m != 0 {
                let row = &table[m.trailing_zeros() as usize];
                for (dst, &src) in hit_buf[..words].iter_mut().zip(&row[..words]) {
                    *dst |= src;
                }
                m &= m - 1;
            }
            &hit_buf[..words]
        };

        let mut carry = 1u64;
        for (slot, &h) in state[..words].iter_mut().zip(hit) {
            let next_carry = *slot >> 63;
            *slot = ((*slot << 1) | carry) & h;
            carry = next_carry;
        }
        for (w, &word) in state[..words].iter().enumerate().skip(best_len / 64).rev() {
            if word != 0 {
                let cur_len = w * 64 + (64 - word.leading_zeros() as usize);
                if cur_len > best_len {
                    best_len = cur_len;
                    best_end = i;
                }
                break;
            }
        }
        if best_len == k {
            break;
        }
    }
    (best_len, best_end)
}

/// Fast path for wildcard-separated patterns like `(?1).*(?2).*(?3)`.
///
/// Single-pass linear scan: maintains a step counter and advances through
/// conditions as matching events are found. O(n) time, O(1) space.
/// Equivalent to lazy NFA matching for this pattern shape.
fn fast_wildcard(events: &[Event], conditions: &[usize], count_all: bool) -> MatchResult {
    let k = conditions.len();
    let mut total = 0;
    let mut step = 0;

    for event in events {
        if event.condition(conditions[step]) {
            step += 1;
            if step >= k {
                total += 1;
                if !count_all {
                    return MatchResult {
                        matched: true,
                        count: 1,
                    };
                }
                step = 0; // Reset for next non-overlapping match
            }
        }
    }

    MatchResult {
        matched: total > 0,
        count: total,
    }
}

/// Event-collecting fast path for wildcard-separated patterns.
///
/// The earliest event for each condition in turn is the chain the lazy
/// search finds first: any chain can be moved to these positions. When the
/// scan runs out of events, the same greedy prefix is the first-explored
/// longest partial chain. O(n) time, stops at the first full match.
fn fast_wildcard_events_into(events: &[Event], conditions: &[usize], out: &mut Vec<i64>) {
    out.clear();
    for event in events {
        if event.condition(conditions[out.len()]) {
            out.push(event.timestamp_us);
            if out.len() == conditions.len() {
                break;
            }
        }
    }
}

fn fast_wildcard_events(events: &[Event], conditions: &[usize]) -> Vec<i64> {
    let mut timestamps = Vec::with_capacity(conditions.len());
    fast_wildcard_events_into(events, conditions, &mut timestamps);
    timestamps
}

/// A non-consuming step inside a gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GapStep {
    /// `.*`
    AnyEvents,
    /// `(?t op N)`
    Gate(TimeOp, i64),
}

/// A normalized gap between two consumers (or the trailing tail gap).
#[derive(Debug, Clone)]
enum Gap {
    /// Provably unsatisfiable (e.g. `(?t>=10)(?t<=5)`).
    Impossible,
    /// Normalized non-consuming steps (empty means adjacent).
    Steps(Vec<GapStep>),
}

impl Gap {
    fn as_slice(&self) -> Option<&[GapStep]> {
        match self {
            Self::Impossible => None,
            Self::Steps(steps) => Some(steps),
        }
    }

    fn is_empty_steps(&self) -> bool {
        matches!(self, Self::Steps(steps) if steps.is_empty())
    }
}

/// Canonicalizes a non-tail gate against `elapsed >= 0`.
enum CanonStep {
    Impossible,
    AnyEvents,
    Gte(i64),
    Lte(i64),
    Eq(i64),
    Ne(i64),
}

fn canonicalize_non_tail(step: GapStep) -> CanonStep {
    match step {
        GapStep::AnyEvents => CanonStep::AnyEvents,
        GapStep::Gate(op, t) => match op {
            TimeOp::Gte => {
                if t <= 0 {
                    CanonStep::AnyEvents
                } else {
                    CanonStep::Gte(t)
                }
            }
            TimeOp::Gt => {
                if t < 0 {
                    CanonStep::AnyEvents
                } else {
                    t.checked_add(1)
                        .map_or(CanonStep::Impossible, CanonStep::Gte)
                }
            }
            TimeOp::Lte => {
                if t < 0 {
                    CanonStep::Impossible
                } else {
                    CanonStep::Lte(t)
                }
            }
            TimeOp::Lt => {
                if t <= 0 {
                    CanonStep::Impossible
                } else {
                    CanonStep::Lte(t - 1)
                }
            }
            TimeOp::Eq => {
                if t < 0 {
                    CanonStep::Impossible
                } else {
                    CanonStep::Eq(t)
                }
            }
            TimeOp::Ne => {
                if t < 0 {
                    CanonStep::AnyEvents
                } else {
                    CanonStep::Ne(t)
                }
            }
        },
    }
}

/// Exact cursor invariants tracked while normalizing the `init` prefix of a
/// non-tail gap:
/// - `lb`: guaranteed lower bound `elapsed(b, p) >= lb` (also holds for all
///   `q >= p` because elapsed time is non-decreasing).
/// - `ub`: guaranteed upper bound `elapsed(b, p) <= ub` at the current `p`
///   only (invalidated whenever a gate can advance `p`).
/// - `exact`: `Some(x)` when `elapsed(b, p) == x` at the current `p`.
/// - `neq_here`: values `v > lb` known to satisfy `elapsed(b, p) != v` at the
///   current `p` (entries `>= T` are invalidated if `p` can advance across
///   them).
struct GapNormalizer {
    out: Vec<GapStep>,
    lb: i64,
    ub: Option<i64>,
    exact: Option<i64>,
    neq_here: BTreeSet<i64>,
}

impl GapNormalizer {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            lb: 0,
            ub: None,
            exact: None,
            neq_here: BTreeSet::new(),
        }
    }

    fn push_gte(&mut self, t: i64) {
        if t <= self.lb {
            return;
        }
        self.lb = t;
        self.ub = None;
        self.exact = None;
        self.neq_here.clear();
        if let Some(GapStep::Gate(TimeOp::Gte, prev)) = self.out.last_mut() {
            *prev = t;
        } else {
            self.out.push(GapStep::Gate(TimeOp::Gte, t));
        }
    }

    fn push_lte_init(&mut self, t: i64) {
        if let Some(GapStep::Gate(TimeOp::Lte, prev)) = self.out.last_mut() {
            if t < *prev {
                *prev = t;
            }
        } else {
            self.out.push(GapStep::Gate(TimeOp::Lte, t));
        }
    }

    /// Applies one `init` step; returns `false` if the gap becomes impossible.
    fn apply_init(&mut self, step: GapStep) -> bool {
        match canonicalize_non_tail(step) {
            CanonStep::Impossible => return false,
            CanonStep::AnyEvents => {}
            CanonStep::Gte(t) => self.push_gte(t),
            CanonStep::Lte(t) => {
                if t < self.lb || self.exact.is_some_and(|x| x > t) {
                    return false;
                }
                if self.exact.is_some() || self.ub.is_some_and(|u| u <= t) {
                    return true;
                }
                self.ub = Some(t);
                if t == self.lb {
                    self.exact = Some(self.lb);
                }
                self.push_lte_init(t);
            }
            CanonStep::Eq(t) => {
                if t < self.lb {
                    return false;
                }
                if self.exact == Some(t) {
                    return true;
                }
                if t == self.lb {
                    // Already know `elapsed(b, p) >= t`, so `== t` only checks `<= t`.
                    self.ub = Some(t);
                    self.exact = Some(t);
                    self.push_lte_init(t);
                } else {
                    self.lb = t;
                    self.ub = Some(t);
                    self.exact = Some(t);
                    self.neq_here.clear();
                    self.out.push(GapStep::Gate(TimeOp::Eq, t));
                }
            }
            CanonStep::Ne(t) => {
                if t < self.lb || self.exact.is_some_and(|x| x != t) {
                    return true;
                }
                if self.exact == Some(t) || t == self.lb {
                    let Some(next) = t.checked_add(1) else {
                        return false;
                    };
                    self.push_gte(next);
                    return true;
                }
                if self.ub.is_some_and(|u| u < t) || self.neq_here.contains(&t) {
                    return true;
                }
                // `Ne(t)` may advance `p` to `elapsed >= t + 1`, invalidating
                // `ub` and any `neq_here` entries strictly greater than `t`.
                self.ub = None;
                self.neq_here.retain(|&v| v < t);
                self.neq_here.insert(t);
                self.out.push(GapStep::Gate(TimeOp::Ne, t));
            }
        }
        true
    }

    fn push_last_any(&mut self) {
        if !matches!(self.out.last(), Some(GapStep::Gate(TimeOp::Gte, _))) {
            self.out.push(GapStep::AnyEvents);
        }
    }

    fn push_last_gte(&mut self, t: i64) {
        if t <= self.lb {
            self.push_last_any();
        } else if let Some(GapStep::Gate(TimeOp::Gte, prev)) = self.out.last_mut() {
            *prev = t;
        } else {
            self.out.push(GapStep::Gate(TimeOp::Gte, t));
        }
    }

    fn push_last_lte(&mut self, t: i64) {
        if let Some(GapStep::Gate(TimeOp::Lte, prev)) = self.out.last_mut()
            && t <= *prev
        {
            *prev = t;
            return;
        }
        self.out.push(GapStep::Gate(TimeOp::Lte, t));
    }

    /// Applies the range-producing `last` step using only invariants that hold
    /// for ALL `q >= p` (`self.lb`, or exact trailing-gate equivalences).
    fn finish(mut self, last_raw: GapStep) -> Gap {
        match canonicalize_non_tail(last_raw) {
            CanonStep::Impossible => return Gap::Impossible,
            CanonStep::AnyEvents => self.push_last_any(),
            CanonStep::Gte(t) => self.push_last_gte(t),
            CanonStep::Lte(t) => {
                if t < self.lb {
                    return Gap::Impossible;
                }
                self.push_last_lte(t);
            }
            CanonStep::Eq(t) => {
                if t < self.lb {
                    return Gap::Impossible;
                }
                if self.out.last() == Some(&GapStep::Gate(TimeOp::Eq, t)) {
                    // Previous `Eq(t)` already yields `[p', first_gt(b, t))`.
                } else if t == self.lb {
                    self.push_last_lte(t);
                } else {
                    self.out.push(GapStep::Gate(TimeOp::Eq, t));
                }
            }
            CanonStep::Ne(t) => {
                if t < self.lb {
                    self.push_last_any();
                } else if t == self.lb {
                    let Some(next) = t.checked_add(1) else {
                        return Gap::Impossible;
                    };
                    self.push_last_gte(next);
                } else if self.out.last() != Some(&GapStep::Gate(TimeOp::Ne, t)) {
                    self.out.push(GapStep::Gate(TimeOp::Ne, t));
                }
            }
        }
        Gap::Steps(self.out)
    }
}

/// Normalizes a non-tail gap while preserving its exact candidate ranges for
/// every anchor `b` and sorted event stream.
fn normalize_non_tail(raw: &[GapStep]) -> Gap {
    let Some((&last_raw, init_raw)) = raw.split_last() else {
        return Gap::Steps(Vec::new());
    };
    let mut norm = GapNormalizer::new();
    for &step in init_raw {
        if !norm.apply_init(step) {
            return Gap::Impossible;
        }
    }
    norm.finish(last_raw)
}

/// Normalizes a tail gap while preserving exact `(earliest, at_end)` semantics
/// including vacuous end-of-stream passes (`<=`, `<`, `>= 0`).
fn normalize_tail(raw: &[GapStep]) -> Gap {
    let mut out: Vec<GapStep> = Vec::with_capacity(raw.len());
    for &step in raw {
        let canon = match step {
            GapStep::AnyEvents | GapStep::Gate(TimeOp::Gte, 0) => GapStep::AnyEvents,
            GapStep::Gate(TimeOp::Gt, t) if t >= 0 => t
                .checked_add(1)
                .map_or(GapStep::Gate(TimeOp::Gt, t), |next| {
                    GapStep::Gate(TimeOp::Gte, next)
                }),
            GapStep::Gate(TimeOp::Lt, t) if t >= 1 => GapStep::Gate(TimeOp::Lte, t - 1),
            other @ GapStep::Gate(..) => other,
        };
        if out.last() == Some(&canon) {
            continue;
        }
        // After a non-vacuous `Gte(t1)` (`t1 >= 1`), `at_end` is always false
        // and `elapsed >= t1`, so subsequent `Gte(t2)` (`t2 >= 1`) and
        // `Ne(t2)` (`t2 <= t1`) collapse cleanly.
        if let Some(GapStep::Gate(TimeOp::Gte, prev)) = out.last_mut()
            && *prev >= 1
        {
            match canon {
                GapStep::Gate(TimeOp::Gte, t2) if t2 >= 1 => {
                    *prev = (*prev).max(t2);
                    continue;
                }
                GapStep::Gate(TimeOp::Ne, t2) if t2 < *prev => {
                    continue;
                }
                GapStep::Gate(TimeOp::Ne, t2) if t2 == *prev => {
                    if let Some(next) = (*prev).checked_add(1) {
                        *prev = next;
                        continue;
                    }
                }
                _ => {}
            }
        }
        out.push(canon);
    }
    Gap::Steps(out)
}

/// A pattern split into event-consuming steps and the gaps after them.
#[derive(Debug, Clone)]
struct Plan {
    /// One entry per `(?N)` (`Some(N - 1)`) or `.` (`None`), in order.
    consumers: Vec<Option<usize>>,
    /// `gaps[k]` holds the normalized non-consuming steps after consumer `k`;
    /// the last entry is the tail after the final consumer. Steps before the
    /// first consumer can only be `.*` (the parser rejects a leading time
    /// constraint), which does not change any result: the start loop already
    /// tries every position.
    gaps: Vec<Gap>,
}

impl Plan {
    fn new(pattern: &CompiledPattern) -> Self {
        let mut consumers = Vec::new();
        let mut gaps = Vec::new();
        let mut current = Vec::new();
        for step in &pattern.steps {
            let consumer = match *step {
                PatternStep::Condition(idx) => Some(idx),
                PatternStep::OneEvent => None,
                PatternStep::AnyEvents => {
                    current.push(GapStep::AnyEvents);
                    continue;
                }
                PatternStep::TimeConstraint(op, threshold) => {
                    current.push(GapStep::Gate(op, threshold));
                    continue;
                }
            };
            if consumers.is_empty() {
                debug_assert!(
                    current.iter().all(|s| matches!(s, GapStep::AnyEvents)),
                    "the parser rejects a time constraint before the first consuming step"
                );
            } else {
                gaps.push(normalize_non_tail(&current));
            }
            current.clear();
            consumers.push(consumer);
        }
        gaps.push(normalize_tail(&current));
        Self { consumers, gaps }
    }
}

/// Monotonic two-pointer cursor tracking `first_ge(b, target)` as anchor `b`
/// sweeps strictly upward through `0..len`.
///
/// Crucially, `pos` depends ONLY on `(b, min_gap_us)` and NEVER on any
/// preceding gate's cursor `p`. Because `events[b].timestamp_us` is
/// non-decreasing in `b`, `pos` is unconditionally monotonic in `b`, giving
/// O(n) total work per gate across an entire level sweep.
#[derive(Clone, Copy)]
struct GateCursor {
    pos: usize,
    /// Minimum tick gap required (`target_seconds * ticks_per_sec`), or
    /// `None` if no `u64` tick gap can satisfy the target (always `len`).
    min_gap_ticks: Option<u64>,
}

impl GateCursor {
    fn ge(threshold: i64, ticks_per_sec: u64) -> Self {
        let min_gap_ticks = if threshold <= 0 {
            Some(0)
        } else {
            threshold.cast_unsigned().checked_mul(ticks_per_sec)
        };
        Self {
            pos: 0,
            min_gap_ticks,
        }
    }

    fn gt(threshold: i64, ticks_per_sec: u64) -> Self {
        let min_gap_ticks = if threshold < 0 {
            Some(0)
        } else {
            threshold
                .checked_add(1)
                .and_then(|t| t.cast_unsigned().checked_mul(ticks_per_sec))
        };
        Self {
            pos: 0,
            min_gap_ticks,
        }
    }

    #[inline]
    fn advance(&mut self, events: &[Event], b: usize) -> usize {
        let len = events.len();
        let Some(min_gap_ticks) = self.min_gap_ticks else {
            return len;
        };
        let mut c = self.pos.max(b + 1);
        if min_gap_ticks == 0 {
            self.pos = c.min(len);
            return self.pos;
        }
        let anchor_ticks = events[b].timestamp_us;
        while c < len
            && events[c]
                .timestamp_us
                .wrapping_sub(anchor_ticks)
                .cast_unsigned()
                < min_gap_ticks
        {
            c += 1;
        }
        self.pos = c;
        c
    }
}

/// Per-step cursor slot for a single gate in a gap sweep.
#[derive(Clone, Copy)]
enum StepCursor {
    None,
    One(GateCursor),
    Two(GateCursor, GateCursor),
}

impl StepCursor {
    fn for_init_step(step: GapStep, ticks_per_sec: u64) -> Self {
        match step {
            GapStep::AnyEvents | GapStep::Gate(TimeOp::Lt | TimeOp::Lte, _) => Self::None,
            GapStep::Gate(TimeOp::Gte | TimeOp::Eq, t) => {
                Self::One(GateCursor::ge(t, ticks_per_sec))
            }
            GapStep::Gate(TimeOp::Gt | TimeOp::Ne, t) => {
                Self::One(GateCursor::gt(t, ticks_per_sec))
            }
        }
    }

    fn for_range_last(step: GapStep, ticks_per_sec: u64) -> Self {
        match step {
            GapStep::AnyEvents => Self::None,
            GapStep::Gate(TimeOp::Lte | TimeOp::Gt, t) => {
                Self::One(GateCursor::gt(t, ticks_per_sec))
            }
            GapStep::Gate(TimeOp::Lt | TimeOp::Gte, t) => {
                Self::One(GateCursor::ge(t, ticks_per_sec))
            }
            GapStep::Gate(TimeOp::Eq | TimeOp::Ne, t) => Self::Two(
                GateCursor::ge(t, ticks_per_sec),
                GateCursor::gt(t, ticks_per_sec),
            ),
        }
    }
}

/// Compact `next_true` table: stores up to 64 entries inline on the stack
/// (zero heap allocations for typical groups of <= 63 filtered events), spills
/// to `u32` (4 bytes/event) whenever `len <= u32::MAX as usize`, and falls
/// back to `usize` only above 4B events.
#[allow(
    clippy::large_enum_variant,
    reason = "stack-local buffer intentionally stores <= 64 u32 indices inline to avoid per-group heap allocation"
)]
enum NextTrue {
    U32(smallvec::SmallVec<[u32; 64]>),
    Usize(Vec<usize>),
}

impl NextTrue {
    fn try_new<const TICKS_PER_SEC: u64>(
        matcher: &Matcher<'_, TICKS_PER_SEC>,
    ) -> Result<Self, PatternError> {
        let len = matcher.len();
        if let Ok(len_u32) = u32::try_from(len) {
            let mut buf = smallvec::SmallVec::<[u32; 64]>::new();
            let total = len + 1;
            if total > buf.inline_size() {
                buf.try_reserve_exact(total)
                    .map_err(|_| Matcher::<TICKS_PER_SEC>::out_of_memory())?;
            }
            buf.resize(total, len_u32);
            Ok(Self::U32(buf))
        } else {
            Ok(Self::Usize(Matcher::<TICKS_PER_SEC>::try_vec(
                len + 1,
                len,
            )?))
        }
    }

    fn fill_from(&mut self, above: &Bits, len: usize) {
        match self {
            Self::U32(buf) => {
                let mut next = u32::try_from(len).expect("len fits in u32");
                buf[len] = next;
                for (i, slot) in buf[..len].iter_mut().enumerate().rev() {
                    if above.get(i) {
                        next = u32::try_from(i).expect("index fits in u32");
                    }
                    *slot = next;
                }
            }
            Self::Usize(buf) => {
                let mut next = len;
                buf[len] = next;
                for (i, slot) in buf[..len].iter_mut().enumerate().rev() {
                    if above.get(i) {
                        next = i;
                    }
                    *slot = next;
                }
            }
        }
    }

    #[inline]
    fn get(&self, i: usize) -> usize {
        match self {
            Self::U32(buf) => buf[i] as usize,
            Self::Usize(buf) => buf[i],
        }
    }
}

/// Up to two half-open position ranges, in ascending order. Empty ranges
/// have `lo >= hi`.
type Ranges = [(usize, usize); 2];

/// Feasibility-then-greedy matcher over one sorted event slice.
///
/// Positions are event indices; `n` denotes the number of events, and a
/// gap's *anchor* is the event its preceding consumer consumed.
/// `TICKS_PER_SEC` is a compile-time constant (`1_000_000` for microseconds,
/// `1_000_000_000` for nanoseconds) so whole-second division stays a constant
/// multiply-shift with zero regression on the microsecond hot path.
struct Matcher<'a, const TICKS_PER_SEC: u64> {
    events: &'a [Event],
    plan: &'a Plan,
}

impl<'a, const TICKS_PER_SEC: u64> Matcher<'a, TICKS_PER_SEC> {
    const fn new(plan: &'a Plan, events: &'a [Event]) -> Self {
        Self { events, plan }
    }

    const fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether consumer `k` can consume event `b`.
    fn consumes(&self, k: usize, b: usize) -> bool {
        self.plan.consumers[k].is_none_or(|cond| self.events[b].condition(cond))
    }

    /// Whole seconds from event `anchor` to event `p` (`p > anchor`).
    ///
    /// Events are sorted, so the true gap is non-negative and (even spanning
    /// ±infinity timestamps) fits in u64; `wrapping_sub` reinterpreted as
    /// u64 IS that gap, and dividing in u64 keeps the i64 conversion exact.
    fn elapsed(&self, anchor: usize, p: usize) -> i64 {
        let gap_ticks = self.events[p]
            .timestamp_us
            .wrapping_sub(self.events[anchor].timestamp_us)
            .cast_unsigned();
        (gap_ticks / TICKS_PER_SEC).cast_signed()
    }

    /// First position in `[lo, n)` whose elapsed time from `anchor` fails `pred`
    /// (`n` if none), given that `pred` holds on a prefix of it (elapsed
    /// time is non-decreasing in position).
    ///
    /// Gallops from `lo` before binary searching, so the cost is logarithmic
    /// in the distance to the answer rather than in the remaining events.
    /// Used by the greedy walk (`sequence_count` / `sequence_match_events`),
    /// where `b` jumps across matches rather than sweeping every index.
    fn first_failing(&self, anchor: usize, lo: usize, pred: impl Fn(i64) -> bool) -> usize {
        let len = self.len();
        let anchor_ticks = self.events[anchor].timestamp_us;
        let holds = |e: &Event| {
            let gap_ticks = e.timestamp_us.wrapping_sub(anchor_ticks).cast_unsigned();
            pred((gap_ticks / TICKS_PER_SEC).cast_signed())
        };
        if lo >= len || !holds(&self.events[lo]) {
            return lo;
        }
        // `pred` holds at `known`; the answer is in (known, bound].
        let mut known = lo;
        let mut step = 1;
        let bound = loop {
            let probe = known.saturating_add(step);
            if probe >= len {
                break len;
            }
            if !holds(&self.events[probe]) {
                break probe;
            }
            known = probe;
            step *= 2;
        };
        known + 1 + self.events[known + 1..bound].partition_point(holds)
    }

    /// Earliest position below `n` where the gate passes, starting at `p`.
    fn gate_earliest(&self, op: TimeOp, threshold: i64, anchor: usize, p: usize) -> Option<usize> {
        let len = self.len();
        if p >= len {
            return None;
        }
        let found = match op {
            TimeOp::Lt | TimeOp::Lte => p,
            TimeOp::Gt | TimeOp::Gte => {
                self.first_failing(anchor, p, |e| !op.evaluate(e, threshold))
            }
            TimeOp::Eq => self.first_failing(anchor, p, |e| e < threshold),
            TimeOp::Ne if self.elapsed(anchor, p) != threshold => p,
            TimeOp::Ne => self.first_failing(anchor, p, |e| e <= threshold),
        };
        (found < len && op.evaluate(self.elapsed(anchor, found), threshold)).then_some(found)
    }

    /// Cursor-backed [`Self::gate_earliest`] for monotonic anchor sweeps.
    fn gate_earliest_cursor(
        &self,
        op: TimeOp,
        threshold: i64,
        anchor: usize,
        p: usize,
        cursor: &mut StepCursor,
    ) -> Option<usize> {
        let len = self.len();
        if p >= len {
            return None;
        }
        let found = match (op, cursor) {
            (TimeOp::Lt | TimeOp::Lte, _) => p,
            (TimeOp::Gt | TimeOp::Gte | TimeOp::Eq, StepCursor::One(c)) => {
                p.max(c.advance(self.events, anchor))
            }
            (TimeOp::Ne, StepCursor::One(c)) => {
                if self.elapsed(anchor, p) == threshold {
                    c.advance(self.events, anchor)
                } else {
                    p
                }
            }
            _ => unreachable!("cursor variant matches gate op"),
        };
        (found < len && op.evaluate(self.elapsed(anchor, found), threshold)).then_some(found)
    }

    /// Cursor-backed candidate ranges for `last` in `reach_next_by_ranges`.
    fn gate_ranges_cursor(
        &self,
        op: TimeOp,
        anchor: usize,
        p: usize,
        cursor: &mut StepCursor,
    ) -> Ranges {
        let len = self.len();
        let none = (len, len);
        if p >= len {
            return [none, none];
        }
        match (op, cursor) {
            (TimeOp::Lt | TimeOp::Lte, StepCursor::One(c)) => {
                [(p, p.max(c.advance(self.events, anchor))), none]
            }
            (TimeOp::Gt | TimeOp::Gte, StepCursor::One(c)) => {
                [(p.max(c.advance(self.events, anchor)), len), none]
            }
            (TimeOp::Eq, StepCursor::Two(lower, upper)) => [
                (
                    p.max(lower.advance(self.events, anchor)),
                    p.max(upper.advance(self.events, anchor)),
                ),
                none,
            ],
            (TimeOp::Ne, StepCursor::Two(lower, upper)) => [
                (p, p.max(lower.advance(self.events, anchor))),
                (p.max(upper.advance(self.events, anchor)), len),
            ],
            _ => unreachable!("cursor variant matches gate op"),
        }
    }

    /// Standalone [`Self::first_candidate`] used by [`Self::walk`].
    fn first_candidate(
        &self,
        k: usize,
        b: usize,
        first_true: impl Fn(usize) -> usize,
    ) -> Option<usize> {
        let len = self.len();
        let p = b + 1;
        if p >= len {
            return None;
        }
        let steps = self.plan.gaps[k].as_slice()?;
        let Some((last, init)) = steps.split_last() else {
            return (first_true(p) == p).then_some(p);
        };
        let mut p = p;
        for step in init {
            if let GapStep::Gate(op, threshold) = *step {
                p = self.gate_earliest(op, threshold, b, p)?;
            }
        }
        let found = match *last {
            GapStep::AnyEvents => first_true(p),
            GapStep::Gate(op, threshold) => match op {
                TimeOp::Lt | TimeOp::Lte => first_true(p),
                TimeOp::Gt | TimeOp::Gte => {
                    first_true(self.first_failing(b, p, |e| !op.evaluate(e, threshold)))
                }
                TimeOp::Eq => first_true(self.first_failing(b, p, |e| e < threshold)),
                TimeOp::Ne => {
                    let found = first_true(p);
                    if found < len && self.elapsed(b, found) == threshold {
                        first_true(self.first_failing(b, found, |e| e <= threshold))
                    } else {
                        found
                    }
                }
            },
        };
        let passes = |found: usize| match *last {
            GapStep::AnyEvents => true,
            GapStep::Gate(op, threshold) => op.evaluate(self.elapsed(b, found), threshold),
        };
        (found < len && passes(found)).then_some(found)
    }

    /// Cursor-backed [`Self::first_candidate`] for O(n) monotonic sweeps.
    fn first_candidate_cursor(
        &self,
        steps: &[GapStep],
        cursors: &mut [StepCursor],
        b: usize,
        next_true: &NextTrue,
    ) -> Option<usize> {
        let len = self.len();
        let mut p = b + 1;
        if p >= len {
            return None;
        }
        let Some((last, init)) = steps.split_last() else {
            return (next_true.get(p) == p).then_some(p);
        };
        for (step, cursor) in init.iter().zip(cursors.iter_mut()) {
            if let GapStep::Gate(op, threshold) = *step {
                p = self.gate_earliest_cursor(op, threshold, b, p, cursor)?;
            }
        }
        let last_cursor = cursors.last_mut().expect("cursor per step");
        let found = match (*last, last_cursor) {
            (GapStep::AnyEvents | GapStep::Gate(TimeOp::Lt | TimeOp::Lte, _), _) => {
                next_true.get(p)
            }
            (GapStep::Gate(TimeOp::Gt | TimeOp::Gte | TimeOp::Eq, _), StepCursor::One(c)) => {
                next_true.get(p.max(c.advance(self.events, b)))
            }
            (GapStep::Gate(TimeOp::Ne, threshold), StepCursor::One(c)) => {
                let found = next_true.get(p);
                if found < len && self.elapsed(b, found) == threshold {
                    next_true.get(c.advance(self.events, b))
                } else {
                    found
                }
            }
            _ => unreachable!("cursor variant matches last step"),
        };
        let passes = |found: usize| match *last {
            GapStep::AnyEvents => true,
            GapStep::Gate(op, threshold) => op.evaluate(self.elapsed(b, found), threshold),
        };
        (found < len && passes(found)).then_some(found)
    }

    /// Cursor-backed candidate ranges for `reach_next_by_ranges`.
    fn candidates_cursor(&self, steps: &[GapStep], cursors: &mut [StepCursor], b: usize) -> Ranges {
        let len = self.len();
        let none = (len, len);
        let mut p = b + 1;
        if p >= len {
            return [none, none];
        }
        let Some((last, init)) = steps.split_last() else {
            return [(p, p + 1), none];
        };
        for (step, cursor) in init.iter().zip(cursors.iter_mut()) {
            if let GapStep::Gate(op, threshold) = *step {
                let Some(found) = self.gate_earliest_cursor(op, threshold, b, p, cursor) else {
                    return [none, none];
                };
                p = found;
            }
        }
        let last_cursor = cursors.last_mut().expect("cursor per step");
        match *last {
            GapStep::AnyEvents => [(p, len), none],
            GapStep::Gate(op, _) => self.gate_ranges_cursor(op, b, p, last_cursor),
        }
    }

    /// Where a full match ends when the last consumer consumed event `b`:
    /// the earliest position the tail can reach, which is `n` when the tail
    /// can only finish at the end of the events (e.g. `.*(?t<5)` after the
    /// last gap event is too late). `None` if the tail cannot finish.
    fn tail_end(&self, b: usize) -> Option<usize> {
        let len = self.len();
        let steps = self.plan.gaps.last().expect("tail gap").as_slice()?;
        let mut earliest = (b + 1 < len).then_some(b + 1);
        let mut at_end = b + 1 >= len;
        for step in steps {
            match *step {
                GapStep::AnyEvents => at_end |= earliest.is_some(),
                GapStep::Gate(op, threshold) => {
                    let vacuous_at_end = matches!(op, TimeOp::Lte | TimeOp::Lt)
                        || (op == TimeOp::Gte && threshold == 0);
                    let skips_to_end = || match op {
                        TimeOp::Lte | TimeOp::Lt => {
                            op.evaluate(self.elapsed(b, len - 1), threshold)
                        }
                        _ => true,
                    };
                    at_end = vacuous_at_end && (at_end || (earliest.is_some() && skips_to_end()));
                    earliest = earliest.and_then(|p| self.gate_earliest(op, threshold, b, p));
                }
            }
        }
        earliest.or_else(|| at_end.then_some(len))
    }

    /// Cursor-backed [`Self::tail_end`] for monotonic sweeps across `b = 0..len`.
    fn tail_end_cursor(
        &self,
        steps: &[GapStep],
        cursors: &mut [StepCursor],
        b: usize,
    ) -> Option<usize> {
        let len = self.len();
        let mut earliest = (b + 1 < len).then_some(b + 1);
        let mut at_end = b + 1 >= len;
        for (step, cursor) in steps.iter().zip(cursors.iter_mut()) {
            match *step {
                GapStep::AnyEvents => at_end |= earliest.is_some(),
                GapStep::Gate(op, threshold) => {
                    let vacuous_at_end = matches!(op, TimeOp::Lte | TimeOp::Lt)
                        || (op == TimeOp::Gte && threshold == 0);
                    let skips_to_end = || match op {
                        TimeOp::Lte | TimeOp::Lt => {
                            op.evaluate(self.elapsed(b, len - 1), threshold)
                        }
                        _ => true,
                    };
                    at_end = vacuous_at_end && (at_end || (earliest.is_some() && skips_to_end()));
                    earliest = earliest
                        .and_then(|p| self.gate_earliest_cursor(op, threshold, b, p, cursor));
                }
            }
        }
        earliest.or_else(|| at_end.then_some(len))
    }

    /// Non-allocating error for a working-memory allocation that failed.
    const fn out_of_memory() -> PatternError {
        PatternError {
            message: Cow::Borrowed("out of memory while matching sequence pattern for one group"),
            position: PatternError::NO_POSITION,
        }
    }

    /// Allocates `len` copies of `value`, reporting failure instead of
    /// aborting the process.
    fn try_vec<T: Clone>(len: usize, value: T) -> Result<Vec<T>, PatternError> {
        let mut v = Vec::new();
        v.try_reserve_exact(len)
            .map_err(|_| Self::out_of_memory())?;
        v.resize(len, value);
        Ok(v)
    }

    /// An all-clear bit set over the event positions (inline up to 128 events).
    fn try_bits(&self) -> Result<Bits, PatternError> {
        let words = self.len().div_ceil(64);
        let mut buf = smallvec::SmallVec::<[u64; 2]>::new();
        if words > buf.inline_size() {
            buf.try_reserve_exact(words)
                .map_err(|_| Self::out_of_memory())?;
        }
        buf.resize(words, 0u64);
        Ok(Bits(buf))
    }

    /// Fills `top` with all positions feasible at consumer `last` (including
    /// the tail gap if `with_tail` is set).
    fn fill_top_level(&self, last: usize, with_tail: bool, top: &mut Bits) {
        let len = self.len();
        let tail = self.plan.gaps.last().expect("tail gap");
        let check_tail = with_tail && !tail.is_empty_steps();
        if !check_tail {
            for b in 0..len {
                if self.consumes(last, b) {
                    top.set(b);
                }
            }
            return;
        }
        let Some(tail_steps) = tail.as_slice() else {
            return;
        };
        let mut cursors: smallvec::SmallVec<[StepCursor; 4]> = tail_steps
            .iter()
            .copied()
            .map(|step| StepCursor::for_init_step(step, TICKS_PER_SEC))
            .collect();
        for b in 0..len {
            if self.consumes(last, b) && self.tail_end_cursor(tail_steps, &mut cursors, b).is_some()
            {
                top.set(b);
            }
        }
    }

    /// Fills `level` for consumer `k` given `next_true` of level `k + 1`.
    fn fill_level(&self, k: usize, next_true: &NextTrue, level: &mut Bits) {
        let Some(steps) = self.plan.gaps[k].as_slice() else {
            return;
        };
        let len = self.len();
        if steps.is_empty() {
            // Adjacent gap: b is feasible iff consumes(k, b) and next_true(b + 1) == b + 1.
            for b in 0..len.saturating_sub(1) {
                if self.consumes(k, b) && next_true.get(b + 1) == b + 1 {
                    level.set(b);
                }
            }
            return;
        }
        let mut cursors: smallvec::SmallVec<[StepCursor; 4]> = steps
            .iter()
            .copied()
            .map(|step| StepCursor::for_init_step(step, TICKS_PER_SEC))
            .collect();
        for b in 0..len {
            if self.consumes(k, b)
                && self
                    .first_candidate_cursor(steps, &mut cursors, b, next_true)
                    .is_some()
            {
                level.set(b);
            }
        }
    }

    /// Rolling 2-buffer feasibility check for `sequence_match`
    /// (`count_all == false`). Uses O(n / 8) bitset memory plus one compact
    /// `NextTrue` table regardless of the number of pattern steps, and
    /// short-circuits as soon as any level becomes empty.
    fn feasibility_match_only(&self, last: usize) -> Result<bool, PatternError> {
        let mut above = self.try_bits()?;
        self.fill_top_level(last, true, &mut above);
        if above.is_empty() {
            return Ok(false);
        }
        if last == 0 {
            return Ok(true);
        }
        let len = self.len();
        let mut current = self.try_bits()?;
        let mut next_true = NextTrue::try_new(self)?;
        for k in (0..last).rev() {
            if self.plan.gaps[k].as_slice().is_none() {
                return Ok(false);
            }
            next_true.fill_from(&above, len);
            current.clear();
            self.fill_level(k, &next_true, &mut current);
            std::mem::swap(&mut above, &mut current);
            if above.is_empty() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `feasible[k]` holds `b` when consumer `k` can consume event `b` and
    /// consumers `k + 1 ..= last` can still follow (plus the tail, if
    /// `with_tail`). Returns `Ok(None)` immediately when any level is empty.
    fn feasibility(
        &self,
        last: usize,
        with_tail: bool,
    ) -> Result<Option<smallvec::SmallVec<[Bits; 8]>>, PatternError> {
        let len = self.len();
        let mut levels = smallvec::SmallVec::<[Bits; 8]>::new();
        if last + 1 > levels.inline_size() {
            levels
                .try_reserve_exact(last + 1)
                .map_err(|_| Self::out_of_memory())?;
        }
        let mut top = self.try_bits()?;
        self.fill_top_level(last, with_tail, &mut top);
        if top.is_empty() {
            return Ok(None);
        }
        levels.push(top);
        if last > 0 {
            let mut next_true = NextTrue::try_new(self)?;
            for k in (0..last).rev() {
                if self.plan.gaps[k].as_slice().is_none() {
                    return Ok(None);
                }
                let above = levels.last().expect("level k + 1");
                next_true.fill_from(above, len);
                let mut level = self.try_bits()?;
                self.fill_level(k, &next_true, &mut level);
                if level.is_empty() {
                    return Ok(None);
                }
                levels.push(level);
            }
        }
        levels.reverse();
        Ok(Some(levels))
    }

    /// The greedy walk from `b0` through consumer `levels.len() - 1`: at each
    /// step, the earliest feasible candidate. Calls `visit(k, b)` for every
    /// consumed position and returns the last one.
    fn walk(&self, levels: &[Bits], b0: usize, mut visit: impl FnMut(usize, usize)) -> usize {
        let len = self.len();
        visit(0, b0);
        let mut b = b0;
        for k in 0..levels.len() - 1 {
            let level = &levels[k + 1];
            // Forward scans: the walk only moves forward, so over a whole
            // sequence_count the scans cover each position O(1) times.
            b = self
                .first_candidate(k, b, |i| level.next_set(i, len))
                .expect("a feasible position has a feasible successor");
            visit(k + 1, b);
        }
        b
    }

    fn execute(&self, count_all: bool) -> Result<MatchResult, PatternError> {
        let len = self.len();
        let num_consumers = self.plan.consumers.len();
        if num_consumers == 0 {
            // Only `.*`: an empty match at every position.
            let count = if count_all { len } else { 1 };
            return Ok(MatchResult {
                matched: true,
                count,
            });
        }
        if !count_all {
            let matched = self.feasibility_match_only(num_consumers - 1)?;
            return Ok(MatchResult {
                matched,
                count: usize::from(matched),
            });
        }
        let Some(levels) = self.feasibility(num_consumers - 1, true)? else {
            return Ok(MatchResult {
                matched: false,
                count: 0,
            });
        };
        let first = &levels[0];
        let mut count = 0;
        let mut start = 0;
        loop {
            let b0 = first.next_set(start, len);
            if b0 == len {
                break;
            }
            count += 1;
            let last = self.walk(&levels, b0, |_, _| {});
            // Non-overlapping: resume after the match. It consumed at least
            // one event, so this always advances.
            start = self.tail_end(last).expect("feasible chain has a tail");
        }
        Ok(MatchResult {
            matched: count > 0,
            count,
        })
    }

    /// Replaces `reach` (the positions consumer `k` can consume on some
    /// chain) with those of consumer `k + 1`.
    ///
    /// For an empty gap, a lone `.*` or a lone gate other than `==`, whether
    /// `b'` is reachable depends on one representative earlier reachable
    /// event (`earliest`/`latest`), running in O(n) with zero extra memory.
    /// Multi-gate and `==` gaps mark every candidate range using monotonic
    /// two-pointer cursors and a lazily allocated difference array, also in
    /// `O(g_k · n)` worst-case time.
    fn reach_next(
        &self,
        k: usize,
        reach: &mut Bits,
        delta: &mut Option<DeltaBuf>,
    ) -> Result<(), PatternError> {
        let Some(steps) = self.plan.gaps[k].as_slice() else {
            reach.clear();
            return Ok(());
        };
        let len = self.len();
        let single_gate = match steps {
            [] | [GapStep::AnyEvents] => None,
            [GapStep::Gate(op, threshold)] if *op != TimeOp::Eq => Some((*op, *threshold)),
            _ => return self.reach_next_by_ranges(steps, k, reach, delta),
        };
        let empty_gap = steps.is_empty();
        let mut next = Bits(std::mem::take(&mut reach.0));
        let (mut earliest, mut latest) = (None::<usize>, None::<usize>);
        for b in 0..len {
            // `latest`/`earliest` cover reachable positions before `b`.
            let reachable = match (single_gate, latest) {
                (_, None) => false,
                (None, Some(last)) => !empty_gap || last + 1 == b,
                (Some((op, threshold)), Some(last)) => {
                    let first = earliest.expect("set with latest");
                    match op {
                        TimeOp::Lt | TimeOp::Lte => op.evaluate(self.elapsed(last, b), threshold),
                        TimeOp::Gt | TimeOp::Gte => op.evaluate(self.elapsed(first, b), threshold),
                        _ => {
                            op.evaluate(self.elapsed(last, b), threshold)
                                || op.evaluate(self.elapsed(first, b), threshold)
                        }
                    }
                }
            };
            // `next` reuses `reach`'s words: read bit `b` before overwriting.
            let was_reachable = next.get(b);
            if was_reachable {
                earliest.get_or_insert(b);
                latest = Some(b);
            }
            if reachable && self.consumes(k + 1, b) {
                next.set(b);
            } else {
                next.unset(b);
            }
        }
        *reach = next;
        Ok(())
    }

    /// [`Self::reach_next`] for multi-gate and `==` gaps: marks every
    /// candidate range of every reachable position with a lazily allocated
    /// difference array and monotonic two-pointer gate cursors.
    fn reach_next_by_ranges(
        &self,
        steps: &[GapStep],
        k: usize,
        reach: &mut Bits,
        delta: &mut Option<DeltaBuf>,
    ) -> Result<(), PatternError> {
        let len = self.len();
        let delta_buf = match delta {
            Some(buf) => {
                buf.clear();
                buf
            }
            None => delta.insert(DeltaBuf::try_new(self)?),
        };
        let mut cursors: smallvec::SmallVec<[StepCursor; 4]> =
            smallvec::SmallVec::with_capacity(steps.len());
        if let Some((&last, init)) = steps.split_last() {
            for &step in init {
                cursors.push(StepCursor::for_init_step(step, TICKS_PER_SEC));
            }
            cursors.push(StepCursor::for_range_last(last, TICKS_PER_SEC));
        }
        for b in (0..len).filter(|&b| reach.get(b)) {
            for (lo, hi) in self.candidates_cursor(steps, &mut cursors, b) {
                if lo < hi {
                    delta_buf.add_range(lo, hi);
                }
            }
        }
        reach.clear();
        delta_buf.apply_to_reach(len, reach, |b| self.consumes(k + 1, b));
        Ok(())
    }

    /// Returns whether any position in `reach` (consumer `num_consumers - 1`)
    /// can complete the tail gap.
    fn reach_has_valid_tail(&self, reach: &Bits) -> bool {
        let tail = self.plan.gaps.last().expect("tail gap");
        if tail.is_empty_steps() {
            return !reach.is_empty();
        }
        let Some(tail_steps) = tail.as_slice() else {
            return false;
        };
        let len = self.len();
        let mut cursors: smallvec::SmallVec<[StepCursor; 4]> = tail_steps
            .iter()
            .copied()
            .map(|step| StepCursor::for_init_step(step, TICKS_PER_SEC))
            .collect();
        let mut b = reach.next_set(0, len);
        while b < len {
            if self.tail_end_cursor(tail_steps, &mut cursors, b).is_some() {
                return true;
            }
            b = reach.next_set(b + 1, len);
        }
        false
    }

    /// Writes the timestamps of the `(?N)` steps on the greedy walk from `b0`
    /// into `out`.
    fn walk_timestamps_into(&self, levels: &[Bits], b0: usize, out: &mut Vec<i64>) {
        out.clear();
        self.walk(levels, b0, |k, b| {
            if self.plan.consumers[k].is_some() {
                out.push(self.events[b].timestamp_us);
            }
        });
    }

    /// Forward-first event extraction: runs the lightweight O(n/8) reachability
    /// pass first to determine whether a full match exists or which furthest
    /// `(?N)` consumer is reachable, avoiding full multi-level feasibility
    /// allocation when no chain (or only step 0) is reached.
    fn execute_events_into(&self, out: &mut Vec<i64>) -> Result<(), PatternError> {
        out.clear();
        let len = self.len();
        let num_consumers = self.plan.consumers.len();
        if num_consumers == 0 {
            return Ok(());
        }

        let mut reach = self.try_bits()?;
        for b in (0..len).filter(|&b| self.consumes(0, b)) {
            reach.set(b);
        }
        let mut delta: Option<DeltaBuf> = None;
        let mut furthest = None;
        let mut reached_last = false;
        for k in 0..num_consumers {
            if reach.is_empty() {
                break;
            }
            if self.plan.consumers[k].is_some() {
                furthest = Some(k);
            }
            if k + 1 == num_consumers {
                reached_last = true;
                break;
            }
            self.reach_next(k, &mut reach, &mut delta)?;
        }

        let Some(furthest) = furthest else {
            return Ok(());
        };
        let has_full_match = reached_last && self.reach_has_valid_tail(&reach);
        drop((reach, delta));

        if has_full_match {
            let levels = self
                .feasibility(num_consumers - 1, true)?
                .expect("reachable position with valid tail admits a full match");
            let b0 = levels[0].next_set(0, len);
            debug_assert!(b0 < len, "full match exists");
            self.walk_timestamps_into(&levels, b0, out);
            return Ok(());
        }

        if furthest == 0 {
            let b0 = (0..len)
                .find(|&b| self.consumes(0, b))
                .expect("consumer 0 was reached");
            out.push(self.events[b0].timestamp_us);
            return Ok(());
        }

        let levels = self
            .feasibility(furthest, false)?
            .expect("the furthest consumer is reachable");
        let b0 = levels[0].next_set(0, len);
        debug_assert!(b0 < len, "the furthest consumer is reachable");
        self.walk_timestamps_into(&levels, b0, out);
        Ok(())
    }
}

/// Difference-array scratch buffer for [`Matcher::reach_next_by_ranges`].
///
/// Selects `Vec<i32>` whenever `len < i32::MAX as usize`, halving peak scratch
/// memory (`80 MB -> 40 MB` at 10M events), with a `Vec<i64>` fallback for
/// streams exceeding `i32::MAX` events.
enum DeltaBuf {
    I32(Vec<i32>),
    I64(Vec<i64>),
}

impl DeltaBuf {
    fn try_new<const TICKS_PER_SEC: u64>(
        matcher: &Matcher<'_, TICKS_PER_SEC>,
    ) -> Result<Self, PatternError> {
        let len = matcher.len();
        if i32::try_from(len).is_ok_and(|n| n < i32::MAX) {
            Ok(Self::I32(Matcher::<TICKS_PER_SEC>::try_vec(len + 1, 0i32)?))
        } else {
            Ok(Self::I64(Matcher::<TICKS_PER_SEC>::try_vec(len + 1, 0i64)?))
        }
    }

    fn clear(&mut self) {
        match self {
            Self::I32(buf) => buf.fill(0),
            Self::I64(buf) => buf.fill(0),
        }
    }

    #[inline]
    fn add_range(&mut self, lo: usize, hi: usize) {
        match self {
            Self::I32(buf) => {
                buf[lo] += 1;
                buf[hi] -= 1;
            }
            Self::I64(buf) => {
                buf[lo] += 1;
                buf[hi] -= 1;
            }
        }
    }

    fn apply_to_reach(&self, len: usize, reach: &mut Bits, consumes: impl Fn(usize) -> bool) {
        match self {
            Self::I32(buf) => {
                let mut covering = 0i32;
                for (b, &d) in buf.iter().take(len).enumerate() {
                    covering += d;
                    if covering > 0 && consumes(b) {
                        reach.set(b);
                    }
                }
            }
            Self::I64(buf) => {
                let mut covering = 0i64;
                for (b, &d) in buf.iter().take(len).enumerate() {
                    covering += d;
                    if covering > 0 && consumes(b) {
                        reach.set(b);
                    }
                }
            }
        }
    }
}

/// A fixed-size set of event positions, one bit each (inline up to 128 events).
struct Bits(smallvec::SmallVec<[u64; 2]>);

impl Bits {
    fn get(&self, i: usize) -> bool {
        self.0[i / 64] >> (i % 64) & 1 == 1
    }

    fn set(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }

    fn unset(&mut self, i: usize) {
        self.0[i / 64] &= !(1 << (i % 64));
    }

    fn clear(&mut self) {
        self.0.fill(0);
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }

    /// The smallest member `>= from`, or `len` (the number of positions) if
    /// there is none.
    fn next_set(&self, from: usize, len: usize) -> usize {
        if from >= len {
            return len;
        }
        let mut word = from / 64;
        let mut bits = self.0[word] & (u64::MAX << (from % 64));
        loop {
            if bits != 0 {
                return (word * 64 + bits.trailing_zeros() as usize).min(len);
            }
            word += 1;
            if word == self.0.len() {
                return len;
            }
            bits = self.0[word];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::parser::parse_pattern;

    fn make_events(data: &[(i64, &[bool])]) -> Vec<Event> {
        data.iter()
            .map(|(ts, conds)| Event::from_bools(*ts, conds))
            .collect()
    }

    #[test]
    fn test_simple_match() {
        let pattern = parse_pattern("(?1)(?2)").unwrap();
        let events = make_events(&[(100, &[true, false]), (200, &[false, true])]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_simple_no_match() {
        let pattern = parse_pattern("(?1)(?2)").unwrap();
        let events = make_events(&[(100, &[false, true]), (200, &[true, false])]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(!result.matched);
    }

    #[test]
    fn test_wildcard_match() {
        let pattern = parse_pattern("(?1).*(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, false]), // gap event
            (300, &[false, false]), // gap event
            (400, &[false, true]),
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_one_event_gap() {
        let pattern = parse_pattern("(?1).(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, false]), // exactly one event gap
            (300, &[false, true]),
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_one_event_gap_too_many() {
        let pattern = parse_pattern("(?1).(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, false]),
            (300, &[false, false]), // two events gap, not one
            (400, &[false, true]),
        ]);
        // The pattern (?1).(?2) requires exactly ONE event between (?1) and (?2)
        // Event at 200 is the "." and event at 300 needs to be (?2) but it's false
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(!result.matched);
    }

    #[test]
    fn test_time_constraint_satisfied() {
        let pattern = parse_pattern("(?1)(?t>=2)(?2)").unwrap();
        // Timestamps in microseconds, threshold in seconds
        let events = make_events(&[
            (0, &[true, false]),
            (3_000_000, &[false, true]), // 3 seconds later >= 2
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_time_constraint_not_satisfied() {
        let pattern = parse_pattern("(?1)(?t>=5)(?2)").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (3_000_000, &[false, true]), // 3 seconds < 5
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(!result.matched);
    }

    #[test]
    fn test_count_non_overlapping() {
        let pattern = parse_pattern("(?1)(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, true]),
            (300, &[true, false]),
            (400, &[false, true]),
        ]);
        let result = execute_pattern(&pattern, &events, true).unwrap();
        assert!(result.matched);
        assert_eq!(result.count, 2);
    }

    #[test]
    fn test_empty_events() {
        let pattern = parse_pattern("(?1)").unwrap();
        let result = execute_pattern(&pattern, &[], false).unwrap();
        assert!(!result.matched);
        assert_eq!(result.count, 0);
    }

    #[test]
    fn test_no_matching_condition() {
        let pattern = parse_pattern("(?1)").unwrap();
        let events = make_events(&[(100, &[false]), (200, &[false])]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(!result.matched);
    }

    #[test]
    fn test_wildcard_zero_events() {
        // .* can match zero events
        let pattern = parse_pattern("(?1).*(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, true]), // both conditions true on same event
        ]);
        // (?1) matches event[0], .* matches 0 events, (?2) needs event[1] which doesn't exist
        // Actually, (?1) consumes event[0] and advances. .* matches 0 events.
        // (?2) tries event[1] which doesn't exist. So this should NOT match.
        // Unless event[0] has cond[1] = true and we can reuse it...
        // No - each step consumes events. (?1) consumed event[0], so (?2) needs another event.
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(!result.matched);
    }

    #[test]
    fn test_adjacent_match() {
        let pattern = parse_pattern("(?1).*(?2)").unwrap();
        let events = make_events(&[(100, &[true, false]), (200, &[false, true])]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_three_step_with_wildcards() {
        let pattern = parse_pattern("(?1).*(?2).*(?3)").unwrap();
        let events = make_events(&[
            (100, &[true, false, false]),
            (200, &[false, false, false]),
            (300, &[false, true, false]),
            (400, &[false, false, false]),
            (500, &[false, false, true]),
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_time_lte_constraint() {
        let pattern = parse_pattern("(?1)(?t<=1)(?2)").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (500_000, &[false, true]), // 0.5 seconds <= 1
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_stacked_wildcards_no_match() {
        // Stacked `.*` (collapsed by the parser) over many non-matching
        // events: no hang, no match.
        let pattern = parse_pattern("(?1).*.*.*.*(?2)").unwrap();
        // Many events that don't match (?2) force extensive backtracking
        let mut event_data: Vec<(i64, &[bool])> = Vec::new();
        let conds_start: [bool; 2] = [true, false];
        let conds_mid: [bool; 2] = [false, false];
        event_data.push((0, &conds_start));
        for i in 1..100 {
            event_data.push((i, &conds_mid));
        }
        let events = make_events(&event_data);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(!result.matched);
    }

    #[test]
    fn test_empty_pattern_steps() {
        // A pattern with no steps should not match anything
        let pattern = CompiledPattern { steps: vec![] };
        let events = make_events(&[(100, &[true])]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(!result.matched);
        assert_eq!(result.count, 0);
    }

    #[test]
    fn test_count_all_no_matches() {
        let pattern = parse_pattern("(?1)(?2)").unwrap();
        let events = make_events(&[(100, &[false, true]), (200, &[false, true])]);
        let result = execute_pattern(&pattern, &events, true).unwrap();
        assert!(!result.matched);
        assert_eq!(result.count, 0);
    }

    #[test]
    fn test_time_eq_constraint() {
        let pattern = parse_pattern("(?1)(?t==2)(?2)").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (2_000_000, &[false, true]), // exactly 2 seconds
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_time_ne_constraint() {
        let pattern = parse_pattern("(?1)(?t!=2)(?2)").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (3_000_000, &[false, true]), // 3 seconds != 2
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_time_gt_constraint() {
        let pattern = parse_pattern("(?1)(?t>5)(?2)").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (6_000_000, &[false, true]), // 6 > 5
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_time_lt_constraint() {
        let pattern = parse_pattern("(?1)(?t<5)(?2)").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (4_000_000, &[false, true]), // 4 < 5
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_single_event_single_condition() {
        let pattern = parse_pattern("(?1)").unwrap();
        let events = make_events(&[(100, &[true])]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_wildcard_at_end() {
        // .* at the end of pattern should still match
        let pattern = parse_pattern("(?1).*").unwrap();
        let events = make_events(&[(100, &[true]), (200, &[false])]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_count_three_non_overlapping() {
        let pattern = parse_pattern("(?1)(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, true]),
            (300, &[true, false]),
            (400, &[false, true]),
            (500, &[true, false]),
            (600, &[false, true]),
        ]);
        let result = execute_pattern(&pattern, &events, true).unwrap();
        assert_eq!(result.count, 3);
    }

    // --- Session 4: Mutation-killing tests for identified gaps ---

    #[test]
    fn test_one_event_dot_with_time_constraint() {
        // Kills mutant: removing last_match_ts update in OneEvent handler.
        // If `.` doesn't set last_match_ts, the following time constraint
        // would use the wrong baseline timestamp (or None).
        let pattern = parse_pattern("(?1).(?t<=3)(?2)").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (1_000_000, &[false, false]), // matched by `.`
            (3_000_000, &[false, true]),  // 2s after the `.` event, <= 3
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);

        // Now verify the time constraint uses the `.` event's timestamp, not (?1)'s
        let pattern2 = parse_pattern("(?1).(?t<=1)(?2)").unwrap();
        let events2 = make_events(&[
            (0, &[true, false]),
            (1_000_000, &[false, false]), // matched by `.` at 1s
            (3_000_000, &[false, true]),  // 2s after `.`, > 1s limit
        ]);
        let result2 = execute_pattern(&pattern2, &events2, false).unwrap();
        assert!(!result2.matched);
    }

    #[test]
    fn test_time_constraint_without_anchor_is_rejected() {
        // A time constraint before any `(?N)` or `.` has nothing to measure
        // from. It used to be treated as always true; ClickHouse 26.9.8.3
        // answers `(?t>0)(?1)` over one c1 event with 0 where that gave true.
        for p in ["(?t<=5)(?1)", ".*(?t<5)(?1)", "(?t<1)(?t<2)(?1)"] {
            let err = parse_pattern(p).unwrap_err();
            assert!(err.message.contains("must follow an event"), "{p}: {err}");
        }
        // After `.` the constraint is anchored at the event `.` consumed.
        let pattern = parse_pattern(".(?t<=5)(?1)").unwrap();
        let events = make_events(&[(100, &[false]), (100, &[true])]);
        assert!(execute_pattern(&pattern, &events, false).unwrap().matched);
    }

    #[test]
    fn test_adjacent_conditions_with_wildcard_keep_adjacency() {
        // `(?1)(?2).*(?3)` requires (?2) on the event right after (?1). The
        // wildcard fast path used to drop that requirement. ClickHouse
        // 26.9.8.3 returns 0 for these events; the old code returned true.
        let pattern = parse_pattern("(?1)(?2).*(?3)").unwrap();
        let events = make_events(&[
            (1, &[true, false, false]),
            (2, &[false, false, true]),
            (3, &[false, true, false]),
            (4, &[false, false, true]),
        ]);
        let result = execute_pattern(&pattern, &events, true).unwrap();
        assert!(!result.matched);
        assert_eq!(result.count, 0);
        // ClickHouse counts 1 for `(?1)(?1).*` over c1,c1,c1,c2,c1 (the old
        // code counted 2).
        let pattern = parse_pattern("(?1)(?1).*").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (0, &[true, false]),
            (0, &[true, false]),
            (0, &[false, true]),
            (1, &[true, false]),
        ]);
        assert_eq!(execute_pattern(&pattern, &events, true).unwrap().count, 1);
    }

    #[test]
    fn test_count_of_pattern_matching_no_events_terminates() {
        // `.*` matches the empty sequence; counting used to restart at the
        // same position forever. ClickHouse 26.9.8.3 counts one match per
        // event (2 here), advancing one event after an empty match.
        let pattern = parse_pattern(".*").unwrap();
        let events = make_events(&[(1, &[true, false]), (2, &[false, true])]);
        assert_eq!(execute_pattern(&pattern, &events, true).unwrap().count, 2);
        let pattern = parse_pattern("(?1).*").unwrap();
        let events = make_events(&[(1, &[true]), (2, &[true]), (3, &[true])]);
        assert_eq!(execute_pattern(&pattern, &events, true).unwrap().count, 3);
    }

    #[test]
    fn test_time_constraint_microsecond_to_second_conversion() {
        // Kills mutant: replacing `/` with `*` in elapsed_us / MICROS_PER_SECOND.
        // Uses non-trivial values where the division matters.
        // 1_500_000 µs = 1.5s, truncated to 1s.
        // With (?t>=2), 1s < 2s → should NOT match.
        let pattern = parse_pattern("(?1)(?t>=2)(?2)").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (1_500_000, &[false, true]), // 1.5s → 1s (integer division) < 2
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(!result.matched);

        // 2_500_000 µs = 2.5s, truncated to 2s. With (?t>=2), 2s >= 2 → match.
        let events2 = make_events(&[(0, &[true, false]), (2_500_000, &[false, true])]);
        let result2 = execute_pattern(&pattern, &events2, false).unwrap();
        assert!(result2.matched);
    }

    #[test]
    fn test_lazy_matching_prefers_advance_over_consume() {
        // Kills mutant: swapping AnyEvents push order (lazy → greedy).
        // With lazy matching, .* matches as few events as possible,
        // enabling more non-overlapping matches when count_all=true.
        let pattern = parse_pattern("(?1).*(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, true]), // lazy: (?2) matches here immediately
            (300, &[true, false]), // start of second match
            (400, &[false, true]), // lazy: (?2) matches here immediately
        ]);
        let result = execute_pattern(&pattern, &events, true).unwrap();
        // Lazy: match (0→1), then (2→3) = 2 non-overlapping matches
        assert!(result.matched);
        assert_eq!(result.count, 2);
    }

    #[test]
    fn test_step_completion_boundary() {
        // Kills mutant: replacing `>=` with `>` in step completion check.
        // A pattern with 2 steps should complete when step_idx == 2 == steps.len().
        let pattern = parse_pattern("(?1)(?2)").unwrap();
        assert_eq!(pattern.steps.len(), 2);
        let events = make_events(&[(100, &[true, false]), (200, &[false, true])]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_match_end_index_for_non_overlapping_count() {
        // Kills mutant: altering match_end return value logic.
        // Verifies that non-overlapping count correctly advances past the match.
        let pattern = parse_pattern("(?1)(?2)").unwrap();
        // Events: c1, c2, c1, c2, c1, c2
        // Matches: (0,1), (2,3), (4,5) = 3 non-overlapping
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, true]),
            (300, &[true, false]),
            (400, &[false, true]),
            (500, &[true, false]),
            (600, &[false, true]),
        ]);
        let result = execute_pattern(&pattern, &events, true).unwrap();
        assert_eq!(result.count, 3);

        // Adjacent events that share: c1, c1c2, c2
        // First match: event 0 (c1) → event 1 (c2). match_end = 1.
        // search_start = 2. Event 2 has c2 only, no c1. No second match.
        let events2 = make_events(&[
            (100, &[true, false]),
            (200, &[true, true]), // both conditions
            (300, &[false, true]),
        ]);
        let result2 = execute_pattern(&pattern, &events2, true).unwrap();
        assert_eq!(result2.count, 1);
    }

    #[test]
    fn test_any_events_at_end_of_stream() {
        // Kills mutant: not handling .* at end of stream when events exhausted.
        // .* should match zero remaining events at the end.
        let pattern = parse_pattern("(?1).*").unwrap();
        let events = make_events(&[(100, &[true])]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    // --- execute_pattern_events tests ---

    #[test]
    fn test_events_simple_match() {
        let pattern = parse_pattern("(?1)(?2)").unwrap();
        let events = make_events(&[(100, &[true, false]), (200, &[false, true])]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, vec![100, 200]);
    }

    #[test]
    fn test_events_no_match() {
        // No complete match: ClickHouse's sequenceMatchEvents returns the
        // longest partial chain — here (?1) matched at 200.
        let pattern = parse_pattern("(?1)(?2)").unwrap();
        let events = make_events(&[(100, &[false, true]), (200, &[true, false])]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, vec![200]);
    }

    #[test]
    fn test_events_with_wildcard() {
        let pattern = parse_pattern("(?1).*(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, false]),
            (300, &[false, true]),
        ]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        // Only condition timestamps, not wildcard
        assert_eq!(result, vec![100, 300]);
    }

    #[test]
    fn test_events_empty_input() {
        let pattern = parse_pattern("(?1)").unwrap();
        let result = execute_pattern_events(&pattern, &[]).unwrap();
        assert_eq!(result, Vec::<i64>::new());
    }

    #[test]
    fn test_events_three_conditions() {
        let pattern = parse_pattern("(?1).*(?2).*(?3)").unwrap();
        let events = make_events(&[
            (10, &[true, false, false]),
            (20, &[false, true, false]),
            (30, &[false, false, true]),
        ]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, vec![10, 20, 30]);
    }

    #[test]
    fn test_events_with_time_constraint() {
        let pattern = parse_pattern("(?1)(?t>=2)(?2)").unwrap();
        let events = make_events(&[(0, &[true, false]), (3_000_000, &[false, true])]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, vec![0, 3_000_000]);
    }

    #[test]
    fn test_events_with_one_event() {
        let pattern = parse_pattern("(?1).(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, false]),
            (300, &[false, true]),
        ]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, vec![100, 300]);
    }

    /// `ClickHouse`'s `sequenceMatchEvents` reports the first chain that reaches
    /// the full length, even if that attempt then fails the trailing gate and a
    /// later attempt completes the pattern (it replaces its answer only for a
    /// strictly longer chain). Here `(?1)` at 13 s is such an attempt: the
    /// events after it are 2, 8 and 11 s away, never 9 s. `ClickHouse` 26.10.2.103
    /// reports `[7, 13]`; this extension reports the chain that matched, with
    /// `(?1)` at 15 s (24 s is 9 s later). The attempt shares its first step
    /// with the match, so dropping the events before the match does not
    /// remove it.
    #[test]
    fn test_events_report_the_completing_chain_not_an_abandoned_attempt() {
        let pattern = parse_pattern("(?2).*(?1)(?t==9)").unwrap();
        // (seconds, condition bitmask): bit 0 is (?1), bit 1 is (?2).
        let rows: [(i64, u32); 10] = [
            (0, 0b01),
            (4, 0b01),
            (7, 0b11),
            (8, 0b10),
            (13, 0b11),
            (15, 0b01),
            (21, 0b11),
            (24, 0b10),
            (26, 0b01),
            (29, 0b10),
        ];
        let events: Vec<Event> = rows
            .iter()
            .map(|&(seconds, mask)| Event::new(seconds * 1_000_000, mask))
            .collect();
        assert_eq!(
            execute_pattern_events(&pattern, &events).unwrap(),
            vec![7_000_000, 15_000_000]
        );
    }

    // --- Fast path tests ---

    #[test]
    fn test_fast_adjacent_skip_correctness() {
        // Regression test: the fast_adjacent path must not skip valid starting
        // positions when an intermediate condition check fails.
        // Events: c1c2, c1, c2. Pattern (?1)(?2).
        // Position 0: events[0]=c1c2, events[1]=c1. c1 doesn't have condition 1 → fail.
        // Position 1: events[1]=c1, events[2]=c2. Match!
        let pattern = parse_pattern("(?1)(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, true]),  // c1c2
            (200, &[true, false]), // c1
            (300, &[false, true]), // c2
        ]);
        let result = execute_pattern(&pattern, &events, true).unwrap();
        assert_eq!(result.count, 1);
    }

    #[test]
    fn test_fast_adjacent_three_step() {
        // Three adjacent conditions: (?1)(?2)(?3)
        let pattern = parse_pattern("(?1)(?2)(?3)").unwrap();
        let events = make_events(&[
            (100, &[true, false, false]),
            (200, &[false, true, false]),
            (300, &[false, false, true]),
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_fast_wildcard_count() {
        // Wildcard-separated pattern counting: (?1).*(?2)
        let pattern = parse_pattern("(?1).*(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, false]), // gap
            (300, &[false, true]),
            (400, &[true, false]),
            (500, &[false, true]),
        ]);
        let result = execute_pattern(&pattern, &events, true).unwrap();
        assert_eq!(result.count, 2);
    }

    #[test]
    fn test_fast_wildcard_no_match() {
        // Wildcard pattern where condition 2 never fires
        let pattern = parse_pattern("(?1).*(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[true, false]),
            (300, &[true, false]),
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(!result.matched);
    }

    #[test]
    fn test_fast_adjacent_insufficient_events() {
        // Fewer events than pattern steps
        let pattern = parse_pattern("(?1)(?2)(?3)").unwrap();
        let events = make_events(&[(100, &[true, false, false]), (200, &[false, true, false])]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(!result.matched);
    }

    #[test]
    fn test_classify_time_constraint_is_complex() {
        // Patterns with time constraints use the general matcher, not fast paths.
        let pattern = parse_pattern("(?1)(?t<=5)(?2)").unwrap();
        let events = make_events(&[(0, &[true, false]), (3_000_000, &[false, true])]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_classify_one_event_is_complex() {
        // Patterns with `.` (OneEvent) use the general matcher.
        let pattern = parse_pattern("(?1).(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, false]),
            (300, &[false, true]),
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);
    }

    #[test]
    fn test_time_constraint_after_wildcard() {
        // Kills mutant: incorrect last_match_ts propagation through .*.
        // After .* matches, the time constraint should use the last
        // matched event's timestamp (from before .*), not the current event.
        let pattern = parse_pattern("(?1).*(?t<=3)(?2)").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (1_000_000, &[false, false]), // consumed by .*
            (2_000_000, &[false, true]),  // 2s from (?1) match, <= 3
        ]);
        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched);

        // Time constraint too tight for the gap
        let pattern2 = parse_pattern("(?1).*(?t<=1)(?2)").unwrap();
        let events2 = make_events(&[
            (0, &[true, false]),
            (1_000_000, &[false, false]),
            (5_000_000, &[false, true]), // 5s from (?1), > 1
        ]);
        let result2 = execute_pattern(&pattern2, &events2, false).unwrap();
        assert!(!result2.matched);
    }

    // --- execute_pattern_events: additional edge case coverage ---

    #[test]
    fn test_events_wildcard_plus_time_constraint() {
        // Verifies timestamp collection when pattern contains both .* and (?t<=N).
        // Only condition timestamps should appear in the result.
        let pattern = parse_pattern("(?1).*(?t<=5)(?2)").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (1_000_000, &[false, false]), // consumed by .*
            (3_000_000, &[false, true]),  // 3s from (?1), <= 5
        ]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, vec![0, 3_000_000]);
    }

    #[test]
    fn test_events_wildcard_time_constraint_fails() {
        // Time constraint not satisfiable: no complete match, so the longest
        // partial chain — just (?1) at t=0 — is returned.
        let pattern = parse_pattern("(?1).*(?t<=1)(?2)").unwrap();
        let events = make_events(&[
            (0, &[true, false]),
            (1_000_000, &[false, false]),
            (5_000_000, &[false, true]), // 5s from (?1), > 1
        ]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, vec![0]);
    }

    #[test]
    fn test_events_stacked_wildcards_and_gates() {
        // Consecutive `.*` runs are collapsed by the parser, so the classic
        // pathological shape stays on the fast path and simply reports
        // no-match.
        let pattern = parse_pattern("(?1).*.*.*.*(?2)").unwrap();
        let mut event_data: Vec<(i64, &[bool])> = Vec::new();
        let conds_start: [bool; 2] = [true, false];
        let conds_mid: [bool; 2] = [false, false];
        event_data.push((0, &conds_start));
        for i in 1..100 {
            event_data.push((i, &conds_mid));
        }
        let events = make_events(&event_data);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        // No (?2) anywhere: the longest partial chain is (?1) at t=0.
        assert_eq!(result, vec![0]);

        // A pattern that cannot be normalized (wildcards interleaved with
        // time constraints) used to exhaust the backtracking search's
        // exploration budget and abort the query. It now completes, with
        // the same longest-partial answer.
        let adversarial =
            parse_pattern("(?1).*(?t>=0).*(?t>=0).*(?t>=0).*(?t>=0).*(?t>=0).*(?2)").unwrap();
        let mut big: Vec<Event> = vec![Event::from_bools(0, &[true, false])];
        for i in 1..3_000i64 {
            big.push(Event::new(i, 0b100));
        }
        assert_eq!(execute_pattern_events(&adversarial, &big).unwrap(), vec![0]);
    }

    #[test]
    fn test_events_empty_pattern() {
        // Empty pattern steps match nothing: empty result.
        let pattern = CompiledPattern { steps: vec![] };
        let events = make_events(&[(100, &[true])]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, Vec::<i64>::new());
    }

    #[test]
    fn test_events_wildcard_zero_events_between_conditions() {
        // .* matching zero events between conditions.
        // (?1) consumes event[0], .* matches zero, (?2) needs event[1].
        let pattern = parse_pattern("(?1).*(?2)").unwrap();
        let events = make_events(&[(100, &[true, false]), (200, &[false, true])]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, vec![100, 200]);
    }

    #[test]
    fn test_events_one_event_gap_fails() {
        // (?1).(?2) with two gap events — no complete match because `.`
        // matches exactly one event; longest partial is (?1) at 100.
        let pattern = parse_pattern("(?1).(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, false]),
            (300, &[false, false]),
            (400, &[false, true]),
        ]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, vec![100]);
    }

    #[test]
    fn test_events_wildcard_at_end_of_stream() {
        // .* at end of pattern when events run out. The .* should match
        // zero remaining events and the pattern should succeed.
        let pattern = parse_pattern("(?1).*").unwrap();
        let events = make_events(&[(100, &[true])]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        // Only one condition timestamp collected
        assert_eq!(result, vec![100]);
    }

    #[test]
    fn test_events_time_constraint_after_one_event() {
        // `.` anchors a following time constraint, so event collection sees
        // the constraint measured from the `.` event.
        let pattern = parse_pattern(".(?t<=5)(?1)").unwrap();
        let events = make_events(&[(100, &[false]), (100, &[true])]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, vec![100]);
    }

    #[test]
    fn test_events_lazy_matching_collects_earliest() {
        // Verifies lazy matching during event collection: .* prefers
        // advancing the pattern over consuming events, so the earliest
        // matching (?2) timestamp is collected.
        let pattern = parse_pattern("(?1).*(?2)").unwrap();
        let events = make_events(&[
            (100, &[true, false]),
            (200, &[false, true]), // earliest (?2) — lazy match picks this
            (300, &[false, false]),
            (400, &[false, true]), // later (?2) — greedy would pick this
        ]);
        let result = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(result, vec![100, 200]);
    }
}

#[cfg(test)]
mod large_gap_tests {
    use super::*;
    use crate::pattern::parser::parse_pattern;

    /// A complex pattern (the time constraint rules out the fast paths) over
    /// a large gap span must still find the match. (The old backtracking
    /// search once reported a false no-match here when its exploration
    /// budget ran out.)
    #[test]
    fn test_large_gap_span_still_matches_complex_pattern() {
        let pattern = parse_pattern("(?1).*(?t>=1)(?2)").unwrap();
        let mut events = Vec::new();
        events.push(Event::from_bools(0, &[true, false]));
        for i in 0..50_000i64 {
            // Gap events: condition 3 fires so they pass update() filters,
            // but they match neither pattern condition.
            events.push(Event::new(1_000_000 + i, 0b100));
        }
        events.push(Event::from_bools(60_000_000, &[false, true]));

        let result = execute_pattern(&pattern, &events, false).unwrap();
        assert!(result.matched, "the match exists");
    }

    /// The events-collecting variant has the same requirement.
    #[test]
    fn test_large_gap_span_events_variant() {
        let pattern = parse_pattern("(?1).(?t>=0)(?2)").unwrap();
        let mut events = Vec::new();
        events.push(Event::from_bools(0, &[true, false]));
        events.push(Event::new(500_000, 0b100));
        events.push(Event::from_bools(1_000_000, &[false, true]));
        // Long tail after the match must not matter.
        for i in 0..20_000i64 {
            events.push(Event::new(2_000_000 + i, 0b100));
        }
        let timestamps = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(timestamps, vec![0, 1_000_000]);
    }
}

#[cfg(test)]
mod time_semantics_tests {
    use super::*;
    use crate::pattern::parser::parse_pattern;

    /// Elapsed time is floored to whole seconds before comparison — the
    /// faithful generalization of `ClickHouse`'s `DateTime` (whole-second)
    /// behavior to microsecond timestamps. 2.5s elapsed counts as 2.
    #[test]
    fn test_elapsed_seconds_floor_for_lte() {
        let pattern = parse_pattern("(?1)(?t<=2)(?2)").unwrap();
        let events = vec![
            Event::from_bools(0, &[true, false]),
            Event::from_bools(2_500_000, &[false, true]), // 2.5s -> floor 2
        ];
        assert!(execute_pattern(&pattern, &events, false).unwrap().matched);
    }

    /// (?t==N) therefore means "elapsed within [N, N+1) seconds".
    #[test]
    fn test_elapsed_seconds_floor_for_eq() {
        let pattern = parse_pattern("(?1)(?t==2)(?2)").unwrap();
        let events = vec![
            Event::from_bools(0, &[true, false]),
            Event::from_bools(2_900_000, &[false, true]), // 2.9s -> floor 2
        ];
        assert!(execute_pattern(&pattern, &events, false).unwrap().matched);

        let events = vec![
            Event::from_bools(0, &[true, false]),
            Event::from_bools(3_000_000, &[false, true]), // 3.0s -> floor 3
        ];
        assert!(!execute_pattern(&pattern, &events, false).unwrap().matched);
    }

    /// `ClickHouse` gap-skip semantics: `(?1)(?t<=N)(?2)` tolerates
    /// non-matching events between the two conditions.
    #[test]
    fn test_time_constraint_skips_gap_events() {
        let pattern = parse_pattern("(?1)(?t<=10)(?2)").unwrap();
        let events = vec![
            Event::from_bools(0, &[true, false]),
            Event::new(2_000_000, 0b100), // gap event (other condition)
            Event::new(3_000_000, 0b100), // gap event
            Event::from_bools(5_000_000, &[false, true]),
        ];
        assert!(execute_pattern(&pattern, &events, false).unwrap().matched);
    }

    /// The gate still rejects matches outside the window even when skipping.
    #[test]
    fn test_time_constraint_gate_still_enforced_with_gaps() {
        let pattern = parse_pattern("(?1)(?t<=2)(?2)").unwrap();
        let events = vec![
            Event::from_bools(0, &[true, false]),
            Event::new(1_000_000, 0b100), // gap inside window
            Event::from_bools(5_000_000, &[false, true]), // outside window
        ];
        assert!(!execute_pattern(&pattern, &events, false).unwrap().matched);
    }

    /// `ClickHouse` end-of-events rule: trailing `(?t<=N)` / `(?t<N)` /
    /// `(?t>=0)` match the empty remainder.
    #[test]
    fn test_trailing_constraints_vacuous_at_end() {
        let events = vec![Event::from_bools(0, &[true])];
        for pattern_str in ["(?1)(?t<=5)", "(?1)(?t<5)", "(?1)(?t>=0)"] {
            let pattern = parse_pattern(pattern_str).unwrap();
            assert!(
                execute_pattern(&pattern, &events, false).unwrap().matched,
                "{pattern_str} must match at end of events"
            );
        }
        // Trailing constraints that need a future event do not match.
        for pattern_str in ["(?1)(?t>=1)", "(?1)(?t>0)", "(?1)(?t==0)"] {
            let pattern = parse_pattern(pattern_str).unwrap();
            assert!(
                !execute_pattern(&pattern, &events, false).unwrap().matched,
                "{pattern_str} must not match at end of events"
            );
        }
    }

    /// `(?t>=N)` waits past arbitrarily many early events.
    #[test]
    fn test_gte_waits_for_later_events() {
        let pattern = parse_pattern("(?1)(?t>=4)(?2)").unwrap();
        let events = vec![
            Event::from_bools(0, &[true, false]),
            Event::from_bools(1_000_000, &[false, true]), // too early
            Event::from_bools(2_000_000, &[false, true]), // too early
            Event::from_bools(5_000_000, &[false, true]), // 5s >= 4 ✓
        ];
        assert!(execute_pattern(&pattern, &events, false).unwrap().matched);
        let timestamps = execute_pattern_events(&pattern, &events).unwrap();
        assert_eq!(timestamps, vec![0, 5_000_000]);
    }
}

/// Differential tests: the matcher must reproduce the original backtracking
/// search (`reference_nfa`) result for result.
#[cfg(test)]
mod differential_tests {
    use super::*;
    use crate::pattern::parser::parse_pattern;
    use crate::pattern::reference_nfa;
    use proptest::prelude::*;

    /// One pattern token: a consumer, `.*`, or a time constraint.
    fn token() -> impl Strategy<Value = String> {
        prop_oneof![
            3 => (1usize..=3).prop_map(|c| format!("(?{c})")),
            1 => Just(".".to_string()),
            2 => Just(".*".to_string()),
            3 => (
                prop::sample::select(vec![">=", "<=", ">", "<", "==", "!="]),
                0i64..4,
            )
                .prop_map(|(op, n)| format!("(?t{op}{n})")),
        ]
    }

    /// A consuming step: `(?N)` or `.`.
    fn consumer() -> impl Strategy<Value = String> {
        prop_oneof![
            3 => (1usize..=3).prop_map(|c| format!("(?{c})")),
            1 => Just(".".to_string()),
        ]
    }

    /// Valid patterns by construction: an optional leading `.*`, a consumer
    /// (time constraints need one before them), then any tokens; plus the
    /// consumer-free pattern `.*`.
    fn pattern() -> impl Strategy<Value = CompiledPattern> {
        prop_oneof![
            20 => (any::<bool>(), consumer(), prop::collection::vec(token(), 0..7)).prop_map(
                |(lead, first, rest)| {
                    let lead = if lead { ".*" } else { "" };
                    format!("{lead}{first}{}", rest.concat())
                }
            ),
            1 => Just(".*".to_string()),
        ]
        .prop_map(|text| parse_pattern(&text).expect("valid by construction"))
    }

    /// Small sorted event sets with many timestamp ties and sub-second
    /// offsets, so the floored-seconds gates hit their boundaries.
    fn events() -> impl Strategy<Value = Vec<Event>> {
        prop::collection::vec(
            (
                0i64..8,
                prop::sample::select(vec![0i64, 400_000, 999_999]),
                0u32..8,
            ),
            0..14,
        )
        .prop_map(|raw| {
            let mut events: Vec<Event> = raw
                .into_iter()
                .map(|(s, us, conds)| Event::new(s * 1_000_000 + us, conds))
                .collect();
            events.sort_by_key(|e| e.timestamp_us);
            events
        })
    }

    fn reference_result(
        pattern: &CompiledPattern,
        events: &[Event],
        count_all: bool,
    ) -> Option<(bool, usize)> {
        reference_nfa::execute_pattern_nfa(pattern, events, count_all)
            .ok()
            .map(|r| (r.matched, r.count))
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(20_000))]

        #[test]
        fn matches_reference(pattern in pattern(), events in events()) {
            for count_all in [false, true] {
                // The reference aborts on its exploration budget; such
                // inputs carry no expected value.
                let Some(expected) = reference_result(&pattern, &events, count_all) else {
                    continue;
                };
                let actual = execute_pattern(&pattern, &events, count_all).unwrap();
                prop_assert_eq!(
                    (actual.matched, actual.count),
                    expected,
                    "count_all={} pattern={:?}",
                    count_all,
                    pattern.steps
                );
            }
        }

        #[test]
        fn events_match_reference(pattern in pattern(), events in events()) {
            if let Ok(expected) = reference_nfa::execute_pattern_events(&pattern, &events) {
                prop_assert_eq!(execute_pattern_events(&pattern, &events).unwrap(), expected);
            }
        }
    }

    /// What separates two consumers in a long pattern: nothing (adjacent),
    /// `.*`, or a time constraint.
    fn separator() -> impl Strategy<Value = String> {
        prop_oneof![
            8 => Just(String::new()),
            3 => Just(".*".to_string()),
            1 => (
                prop::sample::select(vec![">=", "<=", ">", "<", "!="]),
                0i64..6,
            )
                .prop_map(|(op, n)| format!("(?t{op}{n})")),
        ]
    }

    /// Patterns with 28 to 69 consuming steps: past 32 consumers (the
    /// matcher's inline-bitset limit) and long enough to cross 64-bit word
    /// boundaries in its per-step reachability sets.
    fn long_pattern() -> impl Strategy<Value = CompiledPattern> {
        prop::collection::vec((consumer(), separator()), 28..70).prop_map(|parts| {
            let mut text = String::new();
            for (consumer, separator) in &parts {
                text.push_str(consumer);
                text.push_str(separator);
            }
            parse_pattern(&text).expect("valid by construction")
        })
    }

    /// 65 to 299 events, mostly satisfying every condition so that long
    /// patterns match often, with ties and sub-second offsets.
    fn long_events() -> impl Strategy<Value = Vec<Event>> {
        prop::collection::vec(
            (
                0i64..40,
                prop::sample::select(vec![0i64, 400_000, 999_999]),
                prop_oneof![5 => Just(0b111u32), 1 => 0u32..8],
            ),
            65..300,
        )
        .prop_map(|raw| {
            let mut events: Vec<Event> = raw
                .into_iter()
                .map(|(s, us, conds)| Event::new(s * 1_000_000 + us, conds))
                .collect();
            events.sort_by_key(|e| e.timestamp_us);
            events
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(400))]

        /// The same differential check on long patterns and long groups,
        /// which the small generators above never reach.
        #[test]
        fn long_patterns_match_reference(pattern in long_pattern(), events in long_events()) {
            for count_all in [false, true] {
                let Some(expected) = reference_result(&pattern, &events, count_all) else {
                    continue;
                };
                let actual = execute_pattern(&pattern, &events, count_all).unwrap();
                prop_assert_eq!((actual.matched, actual.count), expected);
            }
            if let Ok(expected) = reference_nfa::execute_pattern_events(&pattern, &events) {
                prop_assert_eq!(execute_pattern_events(&pattern, &events).unwrap(), expected);
            }
        }
    }

    /// The input shape behind the quadratic slowdown: `.*` before a time
    /// constraint, a match that never completes, and a large group. The
    /// backtracking search re-scanned the remaining events from every start
    /// (10.8 s at 32,000 events in a release build); this must stay fast.
    #[test]
    fn wildcard_then_gate_scales_linearly() {
        let pattern = parse_pattern("(?1).*(?t<5)(?2).*(?3)").unwrap();
        let n = 1_000_000i64;
        // Every event satisfies (?1) and (?2); (?3) never fires.
        let events: Vec<Event> = (0..n).map(|i| Event::new(i * 1_000, 0b011)).collect();
        let started = std::time::Instant::now();
        assert!(!execute_pattern(&pattern, &events, false).unwrap().matched);
        assert_eq!(execute_pattern(&pattern, &events, true).unwrap().count, 0);
        assert_eq!(execute_pattern_events(&pattern, &events).unwrap().len(), 2);
        // Generous bound for unoptimized test builds; the quadratic search
        // needs hours for this input.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "took {:?}",
            started.elapsed()
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(500))]

        /// Differential test: `Matcher::<NANOS_PER_SEC>` matches the
        /// backtracking reference NFA on nanosecond timestamps for match,
        /// count, and matched-event extraction.
        #[test]
        fn nanos_matcher_matches_reference_nfa(
            pattern_str in prop_oneof![
                Just("(?1)(?t>=1)(?2)".to_string()),
                Just("(?1)(?t<=1)(?2)".to_string()),
                Just("(?1)(?t==1)(?2)".to_string()),
                Just("(?1)(?t!=1)(?2)".to_string()),
                Just("(?1).*(?t>=1)(?t<=2)(?2)".to_string()),
                Just("(?1)(?t<1)(?2)(?t>=1)(?3)".to_string()),
            ],
            raw in prop::collection::vec((0i64..5, 0i64..3, 1u32..8), 0..14),
        ) {
            let pattern = parse_pattern(&pattern_str).unwrap();
            let mut events: Vec<Event> = raw
                .into_iter()
                .map(|(sec, sub, mask)| {
                    // Sub-second offsets spanning 0, 500_000_000, and 999_999_999 ns.
                    let ns = sec * NANOS_PER_SECOND + match sub {
                        0 => 0,
                        1 => 500_000_000,
                        _ => 999_999_999,
                    };
                    Event::new(ns, mask)
                })
                .collect();
            crate::common::event::sort_events(&mut events);

            let got_match = execute_pattern_with_unit(&pattern, &events, false, TimestampUnit::Nanos).unwrap();
            let ref_match = reference_nfa::execute_pattern_nfa_with_unit(&pattern, &events, false, TimestampUnit::Nanos).unwrap();
            prop_assert_eq!(got_match.matched, ref_match.matched);

            let got_count = execute_pattern_with_unit(&pattern, &events, true, TimestampUnit::Nanos).unwrap();
            let ref_count = reference_nfa::execute_pattern_nfa_with_unit(&pattern, &events, true, TimestampUnit::Nanos).unwrap();
            prop_assert_eq!(got_count.count, ref_count.count);

            let got_events = execute_pattern_events_with_unit(&pattern, &events, TimestampUnit::Nanos).unwrap();
            let ref_events = reference_nfa::execute_pattern_events_with_unit(&pattern, &events, TimestampUnit::Nanos).unwrap();
            prop_assert_eq!(got_events, ref_events);
        }
    }
}

#[cfg(test)]
mod memory_tests {
    use super::*;
    use crate::pattern::parser::parse_pattern;

    /// An allocation the system cannot satisfy is a `PatternError`, not an
    /// abort of the host process.
    #[test]
    fn failed_allocation_is_an_error() {
        let _pattern = parse_pattern("(?1).(?2)").unwrap();
        let _events = [Event::new(0, 0b01), Event::new(1, 0b10)];
        let err = Matcher::<MICROS_PER_SEC>::try_vec(usize::MAX / 2, 0u64).unwrap_err();
        assert!(err.message.contains("out of memory"), "{err}");
        assert_eq!(err.position, PatternError::NO_POSITION);
        assert!(
            matches!(err.message, Cow::Borrowed(_)),
            "OOM error must not allocate on the heap"
        );
    }

    #[test]
    fn delta_buf_uses_i32_and_marks_overlapping_ranges() {
        let pattern = parse_pattern("(?1)(?t==1)(?2)").unwrap();
        let plan = Plan::new(&pattern);
        let events = vec![
            Event::new(0, 0b01),
            Event::new(1_000_000, 0b10),
            Event::new(2_000_000, 0b10),
        ];
        let matcher = Matcher::<MICROS_PER_SEC>::new(&plan, &events);
        let mut delta = DeltaBuf::try_new(&matcher).unwrap();
        assert!(matches!(delta, DeltaBuf::I32(_)));
        delta.add_range(1, 2);
        delta.add_range(1, 3);
        let mut reach = matcher.try_bits().unwrap();
        delta.apply_to_reach(events.len(), &mut reach, |b| b > 0);
        assert!(!reach.get(0));
        assert!(reach.get(1));
        assert!(reach.get(2));
        delta.clear();
        reach.clear();
        delta.apply_to_reach(events.len(), &mut reach, |_| true);
        assert!(reach.is_empty());
    }

    /// `Bits::next_set` across word boundaries and at the end.
    #[test]
    fn bits_next_set() {
        let mut bits = Bits(smallvec::smallvec![0; 3]);
        for i in [0, 63, 64, 130] {
            bits.set(i);
        }
        assert_eq!(bits.next_set(0, 140), 0);
        assert_eq!(bits.next_set(1, 140), 63);
        assert_eq!(bits.next_set(64, 140), 64);
        assert_eq!(bits.next_set(65, 140), 130);
        assert_eq!(bits.next_set(131, 140), 140);
        assert_eq!(bits.next_set(140, 140), 140);
        assert!(bits.get(130) && !bits.get(129));
        bits.clear();
        assert_eq!(bits.next_set(0, 140), 140);
    }

    #[test]
    fn shift_and_adjacent_handles_multiword_and_events() {
        // Test k = 64, k = 65 (word boundary), and k = 1000 (late mismatch DoS).
        for k in [1usize, 64, 65, 130, 1000] {
            let mut pat_str = String::new();
            for _ in 0..k - 1 {
                pat_str.push_str("(?1)");
            }
            pat_str.push_str("(?2)");
            let pattern = parse_pattern(&pat_str).unwrap();

            // Late-mismatch stream: every event matches (?1) only, except the final
            // event also matches (?2).
            let n = k + 200;
            let mut events: Vec<Event> = (0..n)
                .map(|i| Event::new(i64::try_from(i).unwrap() * 1_000, 0b01))
                .collect();
            // No match yet: longest partial prefix should be first k-1 events.
            let no_match = execute_pattern(&pattern, &events, false).unwrap();
            assert!(!no_match.matched, "k={k}");
            let partial = execute_pattern_events(&pattern, &events).unwrap();
            assert_eq!(partial.len(), k - 1, "k={k}");
            if k > 1 {
                assert_eq!(partial[0], 0);
                assert_eq!(
                    *partial.last().unwrap(),
                    i64::try_from(k - 2).unwrap() * 1_000
                );
            }

            // Now set (?2) on event[k - 1] AND event[k + 50] (multi-bit event: both (?1) and (?2)).
            events[k - 1].conditions |= 0b10;
            events[k + 50].conditions |= 0b10;
            let m = execute_pattern(&pattern, &events, false).unwrap();
            assert!(m.matched, "k={k}");
            let full = execute_pattern_events(&pattern, &events).unwrap();
            assert_eq!(full.len(), k, "k={k}");
            assert_eq!(full[0], 0);
            assert_eq!(*full.last().unwrap(), i64::try_from(k - 1).unwrap() * 1_000);
        }
    }

    #[test]
    fn gap_normalization_collapses_redundant_gates_and_preserves_semantics() {
        // SEC-1B: 255 repetitions of (?t>=1)(?t!=1) collapse to a single Gte(2) gate.
        let mut pat = String::from("(?1)");
        for _ in 0..255 {
            pat.push_str("(?t>=1)(?t!=1)");
        }
        pat.push_str("(?2)");
        let compiled = parse_pattern(&pat).unwrap();
        let plan = Plan::new(&compiled);
        assert_eq!(plan.gaps.len(), 2);
        assert_eq!(
            plan.gaps[0].as_slice(),
            Some(&[GapStep::Gate(TimeOp::Gte, 2)][..])
        );

        // (?t<=5)(?t>=10) is SATISFIABLE (t=0, t=2s, t=12s) — must NOT become Impossible.
        let sat = parse_pattern("(?1)(?t<=5)(?t>=10)(?2)").unwrap();
        let events = vec![
            Event::new(0, 0b01),
            Event::new(2_000_000, 0b00),
            Event::new(12_000_000, 0b10),
        ];
        assert!(execute_pattern(&sat, &events, false).unwrap().matched);

        // (?t>=10)(?t<=5) IS provably impossible.
        let unsat = parse_pattern("(?1)(?t>=10)(?t<=5)(?2)").unwrap();
        assert!(matches!(Plan::new(&unsat).gaps[0], Gap::Impossible));
        assert!(!execute_pattern(&unsat, &events, false).unwrap().matched);

        // (?t!=5)(?t!=3)(?t!=5): second Ne(5) is NOT redundant because Ne(3) can advance into 5.
        let ne_seq = parse_pattern("(?1)(?t!=5)(?t!=3)(?t!=5)(?2)").unwrap();
        let ev_no = vec![
            Event::new(0, 0b01),
            Event::new(3_000_000, 0b00),
            Event::new(5_000_000, 0b10),
        ];
        assert!(!execute_pattern(&ne_seq, &ev_no, false).unwrap().matched);
        let ev_yes = vec![
            Event::new(0, 0b01),
            Event::new(3_000_000, 0b00),
            Event::new(5_000_000, 0b00),
            Event::new(6_000_000, 0b10),
        ];
        assert!(execute_pattern(&ne_seq, &ev_yes, false).unwrap().matched);

        // Tail (?t<0) still passes vacuously at the final event.
        let vacuous = parse_pattern("(?1)(?t<0)").unwrap();
        let last_only = vec![Event::new(0, 0b01)];
        assert!(
            execute_pattern(&vacuous, &last_only, false)
                .unwrap()
                .matched
        );
    }

    #[test]
    fn two_pointer_cursors_handle_non_monotonic_ne_positions() {
        // SEC-1D counterexample: ts = [0s, 5s, 5s, 10s] with (?1)(?t!=5)(?t==0)(?2).
        // At b=0: Ne(5) jumps to p=3 (elapsed 10 != 0 -> fail).
        // At b=1: Ne(5) stays at p=2 (elapsed 0 == 0 -> match!).
        let pattern = parse_pattern("(?1)(?t!=5)(?t==0)(?2)").unwrap();
        let events = vec![
            Event::new(0, 0b01),
            Event::new(5_000_000, 0b01),
            Event::new(5_000_000, 0b10),
            Event::new(10_000_000, 0b10),
        ];
        let res = execute_pattern(&pattern, &events, true).unwrap();
        assert!(res.matched);
        assert_eq!(res.count, 1);
        assert_eq!(
            execute_pattern_events(&pattern, &events).unwrap(),
            vec![5_000_000, 5_000_000]
        );
    }

    #[test]
    fn nanos_time_constraint_second_boundaries_and_overflow_guards() {
        // 999_999_999 ns floors to 0 s; 1_000_000_000 ns floors to 1 s.
        let ge1 = parse_pattern("(?1)(?t>=1)(?2)").unwrap();
        let lt1 = parse_pattern("(?1)(?t<1)(?2)").unwrap();
        let eq1 = parse_pattern("(?1)(?t==1)(?2)").unwrap();

        // 999_999_999 ns elapsed (< 1 s).
        let sub_sec = vec![Event::new(1, 0b01), Event::new(1_000_000_000, 0b10)];
        assert!(
            !execute_pattern_with_unit(&ge1, &sub_sec, false, TimestampUnit::Nanos)
                .unwrap()
                .matched
        );
        assert!(
            execute_pattern_with_unit(&lt1, &sub_sec, false, TimestampUnit::Nanos)
                .unwrap()
                .matched
        );
        assert_eq!(
            execute_pattern_events_with_unit(&lt1, &sub_sec, TimestampUnit::Nanos).unwrap(),
            vec![1, 1_000_000_000]
        );

        // 1_000_000_000 ns elapsed (== 1 s).
        let exact_1s = vec![Event::new(1, 0b01), Event::new(1_000_000_001, 0b10)];
        assert!(
            execute_pattern_with_unit(&ge1, &exact_1s, false, TimestampUnit::Nanos)
                .unwrap()
                .matched
        );
        assert!(
            execute_pattern_with_unit(&eq1, &exact_1s, false, TimestampUnit::Nanos)
                .unwrap()
                .matched
        );
        assert!(
            !execute_pattern_with_unit(&lt1, &exact_1s, false, TimestampUnit::Nanos)
                .unwrap()
                .matched
        );

        // Extreme i64::MIN -> i64::MAX gap = u64::MAX = 18_446_744_073.709551615 s.
        // GateCursor must never overflow u64 multiplication at or above that threshold.
        let extreme = vec![Event::new(i64::MIN, 0b01), Event::new(i64::MAX, 0b10)];
        let at_least_max_sec = parse_pattern("(?1)(?t>=18446744073)(?2)").unwrap();
        let ge_over = parse_pattern("(?1)(?t>=18446744074)(?2)").unwrap();
        let strictly_over_max_sec = parse_pattern("(?1)(?t>18446744073)(?2)").unwrap();
        let ge_i64_max = parse_pattern("(?1)(?t>=9223372036854775807)(?2)").unwrap();

        assert!(
            execute_pattern_with_unit(&at_least_max_sec, &extreme, false, TimestampUnit::Nanos)
                .unwrap()
                .matched
        );
        assert!(
            !execute_pattern_with_unit(&ge_over, &extreme, false, TimestampUnit::Nanos)
                .unwrap()
                .matched
        );
        assert!(
            !execute_pattern_with_unit(
                &strictly_over_max_sec,
                &extreme,
                false,
                TimestampUnit::Nanos
            )
            .unwrap()
            .matched
        );
        assert!(
            !execute_pattern_with_unit(&ge_i64_max, &extreme, false, TimestampUnit::Nanos)
                .unwrap()
                .matched
        );
    }

    #[test]
    fn prepared_pattern_matches_direct_and_reuses_event_buffer() {
        let patterns = [
            "",
            ".*",
            "(?1)(?2)",
            "(?1).*(?2).*(?3)",
            "(?1)(?t<=5)(?2)(?t>=1)(?3)",
            "(?1).(?2)",
        ];
        // Exercise empty, inline (<= 63 events), and spilled (> 128 events) sizes.
        let small: Vec<Event> = (0..12)
            .map(|i| Event::new(i * 1_000_000, 1u32 << (i % 3)))
            .collect();
        let large: Vec<Event> = (0..160)
            .map(|i| Event::new(i * 1_000_000, 1u32 << (i % 3)))
            .collect();
        let empty: Vec<Event> = Vec::new();

        let mut reused = Vec::new();
        for pat_str in patterns {
            let compiled = if pat_str.is_empty() {
                CompiledPattern { steps: Vec::new() }
            } else {
                parse_pattern(pat_str).unwrap()
            };
            let prepared = PreparedPattern::new(&compiled);
            for stream in [&empty, &small, &large] {
                for unit in [TimestampUnit::Micros, TimestampUnit::Nanos] {
                    for count_all in [false, true] {
                        let direct =
                            execute_pattern_with_unit(&compiled, stream, count_all, unit).unwrap();
                        let prep =
                            execute_prepared_with_unit(&prepared, stream, count_all, unit).unwrap();
                        assert_eq!(prep.matched, direct.matched, "pat={pat_str:?}");
                        assert_eq!(prep.count, direct.count, "pat={pat_str:?}");
                    }
                    let direct_ev =
                        execute_pattern_events_with_unit(&compiled, stream, unit).unwrap();
                    execute_prepared_events_into(&prepared, stream, unit, &mut reused).unwrap();
                    assert_eq!(reused, direct_ev, "events pat={pat_str:?}");
                }
            }
        }
    }
}
