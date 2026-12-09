// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! `sequence_match` and `sequence_count` — Pattern matching over event sequences.
//!
//! These aggregate functions match a mini-regex pattern against a time-ordered
//! stream of events with boolean conditions.
//!
//! # SQL Usage
//!
//! ```sql
//! -- Did the user view a product and then purchase?
//! SELECT user_id,
//!   sequence_match('(?1).*(?2)', event_time,
//!     event_type = 'view',
//!     event_type = 'purchase'
//!   ) as converted
//! FROM events
//! GROUP BY user_id
//!
//! -- Count how many times the pattern occurred
//! SELECT user_id,
//!   sequence_count('(?1).*(?2)', event_time,
//!     event_type = 'view',
//!     event_type = 'purchase'
//!   ) as conversion_count
//! FROM events
//! GROUP BY user_id
//! ```

use std::sync::Arc;

use crate::common::event::{Event, sort_events};
use crate::common::timestamp::TimestampUnit;
use crate::pattern::executor::{
    MatchResult, PreparedPattern, execute_prepared_events_into, execute_prepared_with_unit,
    get_interned_pattern,
};
use crate::pattern::parser::{CompiledPattern, PatternError, parse_pattern};

/// State for `sequence_match` and `sequence_count` aggregate functions.
///
/// Collects timestamped events during `update`, then matches them against
/// the compiled pattern during `finalize`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SequenceState {
    /// Collected events (timestamp + conditions). Sorted in finalize. The
    /// first two live inline: with millions of tiny groups, a heap
    /// allocation per group (freed on another thread) dominated the cost.
    pub events: smallvec::SmallVec<[Event; 2]>,
    /// Pattern string. Shared (`Arc`) by every state of a query that received
    /// it from the same chunk, so a group costs no allocation for it.
    pub pattern_str: Option<Arc<str>>,
    /// Cached pre-normalized pattern (set with the pattern by
    /// [`set_compiled_pattern`](Self::set_compiled_pattern) or FFI fallback, or
    /// compiled on first use in finalize).
    prepared_pattern: Option<Arc<PreparedPattern>>,
    /// Bitwise OR of all event condition masks stored through `update` / FFI.
    /// Packs into the trailing padding of `SequenceState` (0 extra bytes) and
    /// enables O(1) finalize short-circuits when a required `(?N)` never fired.
    pub(crate) seen_conditions: u32,
    /// 1-based slot ID into the process-wide interned pattern table (`0` =
    /// unset or stored in `pattern_str` / `prepared_pattern`). Packs into the
    /// remaining trailing padding of `SequenceState` (0 extra bytes; `FfiState`
    /// stays 80 B), eliminating cross-core `Arc::clone`/`Arc::drop` atomic
    /// refcount contention across millions of parallel partial states.
    pub(crate) pattern_slot: u16,
    /// Whether this state observed at least one row with a non-`NULL`
    /// timestamp (even if all boolean conditions on that row were false).
    /// Allows the FFI layer to validate & record patterns on `NULL`-timestamp
    /// rows while keeping all-`NULL`-timestamp groups returning `NULL` for
    /// `sequence_match` / `sequence_count`.
    pub has_valid_row: bool,
    /// Unit of timestamps stored in [`events`](Self::events) (`Micros` for
    /// `TIMESTAMP`/`TIMESTAMPTZ`, `Nanos` for `TIMESTAMP_NS`/`TIMESTAMPTZ_NS`).
    pub timestamp_unit: TimestampUnit,
}

impl SequenceState {
    /// Creates a new empty state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            events: smallvec::SmallVec::new_const(),
            pattern_str: None,
            prepared_pattern: None,
            seen_conditions: 0,
            pattern_slot: 0,
            has_valid_row: false,
            timestamp_unit: TimestampUnit::Micros,
        }
    }

    /// Whether a pattern has been recorded (either via interned slot or `Arc`).
    #[inline]
    pub(crate) const fn has_pattern(&self) -> bool {
        self.pattern_slot != 0 || self.pattern_str.is_some()
    }

    /// Borrowed text of the recorded pattern, if any.
    #[inline]
    pub(crate) fn pattern_text(&self) -> Option<&str> {
        if self.pattern_slot != 0 {
            get_interned_pattern(self.pattern_slot).map(|e| &*e.text)
        } else {
            self.pattern_str.as_deref()
        }
    }

    /// Sets the pattern string (called once during the first update).
    pub fn set_pattern(&mut self, pattern: &str) {
        if !self.has_pattern() {
            self.pattern_str = Some(Arc::from(pattern));
        }
    }

    /// Sets the pattern string together with its already-compiled form, so
    /// finalize does not parse it again. Ignored if a pattern is already set.
    pub fn set_compiled_pattern(&mut self, pattern: &Arc<str>, compiled: &Arc<CompiledPattern>) {
        if !self.has_pattern() {
            self.pattern_str = Some(Arc::clone(pattern));
            self.prepared_pattern = Some(Arc::new(PreparedPattern::new(compiled)));
        }
    }

    /// Sets the pattern string together with a shared pre-normalized plan.
    /// Ignored if a pattern is already set.
    #[inline]
    pub(crate) fn set_prepared_pattern(
        &mut self,
        pattern: &Arc<str>,
        prepared: &Arc<PreparedPattern>,
    ) {
        if !self.has_pattern() {
            self.pattern_str = Some(Arc::clone(pattern));
            self.prepared_pattern = Some(Arc::clone(prepared));
        }
    }

    /// Populates `prepared_pattern` if missing without replacing `pattern_str`
    /// (avoiding unnecessary atomic refcount churn when the text already matches).
    #[inline]
    pub(crate) fn ensure_prepared_pattern(&mut self, prepared: &Arc<PreparedPattern>) {
        if self.pattern_slot == 0 && self.prepared_pattern.is_none() {
            self.prepared_pattern = Some(Arc::clone(prepared));
        }
    }

    /// Adds an event to the state.
    ///
    /// Only events where at least one condition is true are stored,
    /// as events with all-false conditions cannot match any `(?N)` step.
    pub fn update(&mut self, event: Event) {
        self.has_valid_row = true;
        if event.has_any_condition() {
            self.seen_conditions |= event.conditions;
            self.events.push(event);
        }
    }

    /// Combines two states by concatenating their event lists, returning a new state.
    ///
    /// Events do not need to be in sorted order during combine because
    /// `execute()` sorts them before pattern matching.
    #[must_use]
    pub fn combine(&self, other: &Self) -> Self {
        let mut events = smallvec::SmallVec::with_capacity(self.events.len() + other.events.len());
        events.extend_from_slice(&self.events);
        events.extend_from_slice(&other.events);
        let (pattern_slot, pattern_str, prepared_pattern) = if self.has_pattern() {
            (
                self.pattern_slot,
                self.pattern_str.clone(),
                self.prepared_pattern.clone(),
            )
        } else {
            (
                other.pattern_slot,
                other.pattern_str.clone(),
                other.prepared_pattern.clone(),
            )
        };
        Self {
            events,
            pattern_str,
            prepared_pattern,
            seen_conditions: self.seen_conditions | other.seen_conditions,
            pattern_slot,
            has_valid_row: self.has_valid_row || other.has_valid_row,
            timestamp_unit: self.timestamp_unit.combine(other.timestamp_unit),
        }
    }

    /// Combines another state into `self` in-place by appending its events.
    ///
    /// This is the preferred combine method for sequential (left-fold) chains.
    /// By extending `self.events` in-place, Vec's doubling growth strategy
    /// provides O(N) amortized total copies for a chain of N single-event
    /// combines, compared to O(N²) when allocating a new Vec per combine.
    ///
    /// When `self` has no pattern yet it takes `other`'s, together with
    /// `other`'s compiled form, so finalize does not recompile it. (The FFI
    /// layer rejects groups whose rows carry different patterns.)
    pub fn combine_in_place(&mut self, other: &Self) {
        if !other.events.is_empty() {
            self.events.extend_from_slice(&other.events);
        }
        self.seen_conditions |= other.seen_conditions;
        self.has_valid_row |= other.has_valid_row;
        self.timestamp_unit = self.timestamp_unit.combine(other.timestamp_unit);
        if !self.has_pattern() {
            self.pattern_slot = other.pattern_slot;
            if other.pattern_slot == 0 {
                self.pattern_str.clone_from(&other.pattern_str);
                self.prepared_pattern.clone_from(&other.prepared_pattern);
            }
        } else if self.pattern_slot == 0 && self.prepared_pattern.is_none() {
            if other.pattern_slot != 0 {
                self.pattern_slot = other.pattern_slot;
            } else {
                self.prepared_pattern.clone_from(&other.prepared_pattern);
            }
        }
    }

    /// Ensures `prepared_pattern` is compiled from `pattern_str` (used only
    /// when `pattern_slot == 0`).
    fn prepare(&mut self) -> Result<&PreparedPattern, PatternError> {
        if self.prepared_pattern.is_none() {
            let pattern_str = self.pattern_str.as_deref().unwrap_or("");
            let compiled = parse_pattern(pattern_str)?;
            self.prepared_pattern = Some(Arc::new(PreparedPattern::new(&compiled)));
        }
        Ok(self
            .prepared_pattern
            .as_deref()
            .expect("prepared_pattern was set on the line above"))
    }

    /// Compiles the pattern and executes it against the sorted event stream.
    ///
    /// When `trust_seen` is `true` (FFI callbacks, where every push updates
    /// `seen_conditions`), skips scanning `events` on impossible groups in O(1);
    /// direct Rust callers recompute `seen` from `events` so direct `pub events`
    /// mutation remains exact.
    fn execute(&mut self, count_all: bool, trust_seen: bool) -> Result<MatchResult, PatternError> {
        let seen = if trust_seen {
            self.seen_conditions
        } else {
            self.events.iter().fold(0u32, |acc, e| acc | e.conditions)
        };
        if self.pattern_slot != 0
            && let Some(entry) = get_interned_pattern(self.pattern_slot)
        {
            if let Some(early) =
                entry
                    .prepared
                    .fast_short_circuit(seen, self.events.len(), count_all)
            {
                return Ok(early);
            }
            sort_events(&mut self.events);
            return execute_prepared_with_unit(
                &entry.prepared,
                &self.events,
                count_all,
                self.timestamp_unit,
            );
        }
        self.prepare()?;
        let prepared = self
            .prepared_pattern
            .as_deref()
            .expect("prepared_pattern was set on the line above");
        if let Some(early) = prepared.fast_short_circuit(seen, self.events.len(), count_all) {
            return Ok(early);
        }
        sort_events(&mut self.events);
        let prepared = self
            .prepared_pattern
            .as_deref()
            .expect("prepared_pattern was set on the line above");
        execute_prepared_with_unit(prepared, &self.events, count_all, self.timestamp_unit)
    }

    /// Executes `sequence_match` — returns true if the pattern matches.
    ///
    /// # Errors
    ///
    /// Returns `PatternError` if the pattern string is invalid.
    pub fn finalize_match(&mut self) -> Result<bool, PatternError> {
        Ok(self.execute(false, false)?.matched)
    }

    /// FFI fast path for `sequence_match` trusting `seen_conditions` in O(1).
    pub(crate) fn finalize_match_ffi(&mut self) -> Result<bool, PatternError> {
        Ok(self.execute(false, true)?.matched)
    }

    /// Executes `sequence_count` — returns the number of non-overlapping matches.
    ///
    /// # Errors
    ///
    /// Returns `PatternError` if the pattern string is invalid.
    pub fn finalize_count(&mut self) -> Result<i64, PatternError> {
        Ok(i64::try_from(self.execute(true, false)?.count).unwrap_or(i64::MAX))
    }

    /// FFI fast path for `sequence_count` trusting `seen_conditions` in O(1).
    pub(crate) fn finalize_count_ffi(&mut self) -> Result<i64, PatternError> {
        Ok(i64::try_from(self.execute(true, true)?.count).unwrap_or(i64::MAX))
    }

    /// Executes `sequence_match_events`, writing matched step timestamps into
    /// `out` so the FFI finalize loop can reuse one buffer across all groups.
    pub(crate) fn finalize_events_into(
        &mut self,
        out: &mut Vec<i64>,
        trust_seen: bool,
    ) -> Result<(), PatternError> {
        let seen = if trust_seen {
            self.seen_conditions
        } else {
            self.events.iter().fold(0u32, |acc, e| acc | e.conditions)
        };
        if self.pattern_slot != 0
            && let Some(entry) = get_interned_pattern(self.pattern_slot)
        {
            if entry
                .prepared
                .events_guaranteed_empty(seen, self.events.len())
            {
                out.clear();
                return Ok(());
            }
            sort_events(&mut self.events);
            return execute_prepared_events_into(
                &entry.prepared,
                &self.events,
                self.timestamp_unit,
                out,
            );
        }
        self.prepare()?;
        let prepared = self
            .prepared_pattern
            .as_deref()
            .expect("prepared_pattern was set on the line above");
        if prepared.events_guaranteed_empty(seen, self.events.len()) {
            out.clear();
            return Ok(());
        }
        sort_events(&mut self.events);
        let prepared = self
            .prepared_pattern
            .as_deref()
            .expect("prepared_pattern was set on the line above");
        execute_prepared_events_into(prepared, &self.events, self.timestamp_unit, out)
    }

    /// Executes `sequence_match_events` — returns timestamps of matched `(?N)` steps.
    ///
    /// Returns a vector of timestamps, one per `(?N)` condition step in the pattern.
    /// If the pattern does not match, returns the longest partial chain the
    /// search reached (empty when not even the first step matched).
    ///
    /// # Errors
    ///
    /// Returns `PatternError` if the pattern string is invalid.
    pub fn finalize_events(&mut self) -> Result<Vec<i64>, PatternError> {
        let mut out = Vec::new();
        self.finalize_events_into(&mut out, false)?;
        Ok(out)
    }
}

impl Default for SequenceState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_event(ts: i64, conds: &[bool]) -> Event {
        Event::from_bools(ts, conds)
    }

    #[test]
    fn test_empty_state() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)");
        assert!(!state.finalize_match().unwrap());
        assert_eq!(state.finalize_count().unwrap(), 0);
    }

    #[test]
    fn test_simple_match() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?2)");
        state.update(make_event(100, &[true, false]));
        state.update(make_event(200, &[false, true]));
        assert!(state.finalize_match().unwrap());
    }

    #[test]
    fn test_simple_no_match() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?2)");
        state.update(make_event(100, &[false, true])); // wrong order
        state.update(make_event(200, &[true, false]));
        assert!(!state.finalize_match().unwrap());
    }

    #[test]
    fn test_wildcard_match() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1).*(?2)");
        state.update(make_event(100, &[true, false]));
        state.update(make_event(200, &[false, false])); // gap
        state.update(make_event(300, &[false, true]));
        assert!(state.finalize_match().unwrap());
    }

    #[test]
    fn test_count_multiple() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?2)");
        state.update(make_event(100, &[true, false]));
        state.update(make_event(200, &[false, true]));
        state.update(make_event(300, &[true, false]));
        state.update(make_event(400, &[false, true]));
        assert_eq!(state.finalize_count().unwrap(), 2);
    }

    #[test]
    fn test_time_constraint() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?t<=2)(?2)");
        state.update(make_event(0, &[true, false]));
        state.update(make_event(1_000_000, &[false, true])); // 1s <= 2s
        assert!(state.finalize_match().unwrap());
    }

    #[test]
    fn test_time_constraint_fails() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?t<=1)(?2)");
        state.update(make_event(0, &[true, false]));
        state.update(make_event(3_000_000, &[false, true])); // 3s > 1s
        assert!(!state.finalize_match().unwrap());
    }

    #[test]
    fn test_combine() {
        let mut a = SequenceState::new();
        a.set_pattern("(?1).*(?2)");
        a.update(make_event(100, &[true, false]));

        let mut b = SequenceState::new();
        b.update(make_event(200, &[false, true]));

        let mut combined = a.combine(&b);
        assert!(combined.finalize_match().unwrap());
    }

    #[test]
    fn test_invalid_pattern() {
        let mut state = SequenceState::new();
        state.set_pattern("(?x)");
        state.update(make_event(100, &[true]));
        assert!(state.finalize_match().is_err());
    }

    #[test]
    fn test_three_step_pattern() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1).*(?2).*(?3)");
        state.update(make_event(100, &[true, false, false]));
        state.update(make_event(200, &[false, true, false]));
        state.update(make_event(300, &[false, false, true]));
        assert!(state.finalize_match().unwrap());
    }

    #[test]
    fn test_unsorted_input() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?2)");
        // Insert out of order
        state.update(make_event(200, &[false, true]));
        state.update(make_event(100, &[true, false]));
        assert!(state.finalize_match().unwrap());
    }

    #[test]
    fn test_non_overlapping_count() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?2)");
        // Three possible matches, but non-overlapping means events can't be reused
        state.update(make_event(100, &[true, false]));
        state.update(make_event(200, &[false, true]));
        state.update(make_event(300, &[true, false]));
        state.update(make_event(400, &[false, true]));
        state.update(make_event(500, &[true, false]));
        state.update(make_event(600, &[false, true]));
        assert_eq!(state.finalize_count().unwrap(), 3);
    }

    #[test]
    fn test_no_pattern_set() {
        // When no pattern is set, pattern_str defaults to None → empty string → error
        let mut state = SequenceState::new();
        state.update(make_event(100, &[true]));
        assert!(state.finalize_match().is_err());
    }

    #[test]
    fn test_set_pattern_only_first_call() {
        // set_pattern should only set the pattern on the first call
        let mut state = SequenceState::new();
        state.set_pattern("(?1)");
        state.set_pattern("(?2)"); // ignored
        assert_eq!(state.pattern_str.as_deref(), Some("(?1)"));
    }

    #[test]
    fn test_combine_preserves_pattern() {
        let mut a = SequenceState::new();
        a.set_pattern("(?1)(?2)");
        a.update(make_event(100, &[true, false]));

        let mut b = SequenceState::new();
        // No pattern set on b
        b.update(make_event(200, &[false, true]));

        let mut combined = a.combine(&b);
        // Pattern should come from a
        assert!(combined.finalize_match().unwrap());
    }

    #[test]
    fn test_combine_both_empty() {
        let a = SequenceState::new();
        let b = SequenceState::new();
        let combined = a.combine(&b);
        assert!(combined.events.is_empty());
        assert!(combined.pattern_str.is_none());
    }

    #[test]
    fn test_all_false_events_filtered() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)");
        state.update(make_event(100, &[false, false]));
        state.update(make_event(200, &[false, false]));
        assert!(state.events.is_empty()); // all filtered out
        assert!(!state.finalize_match().unwrap());
    }

    #[test]
    fn test_count_with_no_matches() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?2)");
        state.update(make_event(100, &[true, false]));
        // No (?2) event
        assert_eq!(state.finalize_count().unwrap(), 0);
    }

    #[test]
    fn test_match_with_time_constraint_and_wildcard() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1).*(?t<=5)(?2)");
        state.update(make_event(0, &[true, false]));
        state.update(make_event(1_000_000, &[false, false])); // gap
        state.update(make_event(2_000_000, &[false, true])); // 2s <= 5s from last match
        assert!(state.finalize_match().unwrap());
    }

    // --- Mutation testing coverage: combine_in_place ---

    #[test]
    fn test_combine_in_place_basic() {
        let mut a = SequenceState::new();
        a.set_pattern("(?1).*(?2)");
        a.update(make_event(100, &[true, false]));

        let mut b = SequenceState::new();
        b.update(make_event(200, &[false, true]));

        a.combine_in_place(&b);
        assert_eq!(a.events.len(), 2);
        assert!(a.finalize_match().unwrap());
    }

    #[test]
    fn test_combine_in_place_preserves_pattern() {
        let mut a = SequenceState::new();
        a.set_pattern("(?1)(?2)");
        a.update(make_event(100, &[true, false]));

        let mut b = SequenceState::new();
        // b has no pattern
        b.update(make_event(200, &[false, true]));

        a.combine_in_place(&b);
        assert_eq!(a.pattern_str.as_deref(), Some("(?1)(?2)"));
        assert!(a.finalize_match().unwrap());
    }

    #[test]
    fn test_combine_in_place_takes_pattern_from_other() {
        let mut a = SequenceState::new();
        // a has no pattern
        a.update(make_event(100, &[true, false]));

        let mut b = SequenceState::new();
        b.set_pattern("(?1)(?2)");
        b.update(make_event(200, &[false, true]));

        a.combine_in_place(&b);
        assert_eq!(a.pattern_str.as_deref(), Some("(?1)(?2)"));
        assert!(a.finalize_match().unwrap());
    }

    // --- Session 3: Mutation-killing boundary tests ---

    #[test]
    fn test_combine_in_place_preserves_compiled_pattern() {
        // After set_pattern + finalize, compiled_pattern is populated.
        // combine_in_place must keep it when the target already has a pattern.
        let mut a = SequenceState::new();
        a.set_pattern("(?1)(?2)");
        a.update(make_event(100, &[true, false]));
        // Trigger compilation
        let _ = a.finalize_match();

        let mut b = SequenceState::new();
        b.set_pattern("(?1)(?2)");
        b.update(make_event(200, &[false, true]));

        a.combine_in_place(&b);
        // a already had a pattern, so its prepared form is kept (dropping it
        // would still give the right answer, but recompile for no reason).
        assert!(a.prepared_pattern.is_some());
        assert!(a.finalize_match().unwrap());

        // API-1: `combine` preserves `prepared_pattern` just like `combine_in_place`.
        let combined = a.combine(&b);
        assert!(combined.prepared_pattern.is_some());
        let empty = SequenceState::new();
        let from_other = empty.combine(&a);
        assert!(from_other.prepared_pattern.is_some());
        assert!(from_other.has_valid_row);
    }

    #[test]
    fn test_combine_events_extend_not_replace() {
        // Kills mutant: replace extend_from_slice with assignment/clear.
        let mut a = SequenceState::new();
        a.set_pattern("(?1)(?2)");
        a.update(make_event(100, &[true, false]));
        a.update(make_event(200, &[true, false]));

        let mut b = SequenceState::new();
        b.update(make_event(300, &[false, true]));

        a.combine_in_place(&b);
        // Should have all 3 events, not just b's
        assert_eq!(a.events.len(), 3);
    }

    #[test]
    fn test_sequence_state_layout_with_smallvec_union() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<SequenceState>(), 72);
    }

    #[test]
    fn test_empty_pattern_string_errors() {
        // Boundary: empty string pattern should produce an error.
        let mut state = SequenceState::new();
        state.set_pattern("");
        state.update(make_event(100, &[true]));
        assert!(state.finalize_match().is_err());
    }

    // --- sequence_match_events tests ---

    #[test]
    fn test_events_simple_two_step() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?2)");
        state.update(make_event(100, &[true, false]));
        state.update(make_event(200, &[false, true]));
        let events = state.finalize_events().unwrap();
        assert_eq!(events, vec![100, 200]);
    }

    #[test]
    fn test_events_with_wildcard() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1).*(?2)");
        state.update(make_event(100, &[true, false]));
        state.update(make_event(200, &[false, false])); // gap
        state.update(make_event(300, &[false, true]));
        let events = state.finalize_events().unwrap();
        // Only condition steps are returned, not wildcard events
        assert_eq!(events, vec![100, 300]);
    }

    #[test]
    fn test_events_no_match_empty() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?2)");
        state.update(make_event(100, &[false, true])); // wrong order
        state.update(make_event(200, &[true, false]));
        let events = state.finalize_events().unwrap();
        // Longest partial chain (ClickHouse semantics): (?1) matched at 200.
        assert_eq!(events, vec![200]);
    }

    #[test]
    fn test_events_empty_state() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)");
        let events = state.finalize_events().unwrap();
        assert_eq!(events, Vec::<i64>::new());
    }

    #[test]
    fn test_events_three_step_pattern() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1).*(?2).*(?3)");
        state.update(make_event(100, &[true, false, false]));
        state.update(make_event(200, &[false, true, false]));
        state.update(make_event(300, &[false, false, true]));
        let events = state.finalize_events().unwrap();
        assert_eq!(events, vec![100, 200, 300]);
    }

    #[test]
    fn test_events_with_time_constraint() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?t>=2)(?2)");
        state.update(make_event(0, &[true, false]));
        state.update(make_event(3_000_000, &[false, true])); // 3s >= 2
        let events = state.finalize_events().unwrap();
        assert_eq!(events, vec![0, 3_000_000]);
    }

    #[test]
    fn test_events_time_constraint_fails_empty() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?t>=5)(?2)");
        state.update(make_event(0, &[true, false]));
        state.update(make_event(1_000_000, &[false, true])); // 1s < 5
        let events = state.finalize_events().unwrap();
        // The >=5s gate is never satisfied: longest partial chain is (?1).
        assert_eq!(events, vec![0]);
    }

    #[test]
    fn test_events_invalid_pattern_error() {
        let mut state = SequenceState::new();
        state.set_pattern("(?x)");
        state.update(make_event(100, &[true]));
        assert!(state.finalize_events().is_err());
    }

    #[test]
    fn test_events_single_condition() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)");
        state.update(make_event(42, &[true]));
        let events = state.finalize_events().unwrap();
        assert_eq!(events, vec![42]);
    }

    #[test]
    fn test_events_returns_first_match() {
        // When multiple matches exist, returns the first (earliest) one
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?2)");
        state.update(make_event(100, &[true, false]));
        state.update(make_event(200, &[false, true]));
        state.update(make_event(300, &[true, false]));
        state.update(make_event(400, &[false, true]));
        let events = state.finalize_events().unwrap();
        assert_eq!(events, vec![100, 200]); // first match
    }

    #[test]
    fn test_events_unsorted_input() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1)(?2)");
        state.update(make_event(200, &[false, true]));
        state.update(make_event(100, &[true, false]));
        let events = state.finalize_events().unwrap();
        assert_eq!(events, vec![100, 200]);
    }

    #[test]
    fn test_events_with_one_event_gap() {
        let mut state = SequenceState::new();
        state.set_pattern("(?1).(?2)");
        state.update(make_event(100, &[true, false, false]));
        // The `.` gap event must have at least one condition true to pass the filter
        state.update(make_event(200, &[false, false, true])); // one event gap
        state.update(make_event(300, &[false, true, false]));
        let events = state.finalize_events().unwrap();
        // Only (?1) and (?2) timestamps, not the `.` event
        assert_eq!(events, vec![100, 300]);
    }

    #[test]
    fn test_events_combine_then_finalize() {
        let mut a = SequenceState::new();
        a.set_pattern("(?1).*(?2)");
        a.update(make_event(100, &[true, false]));

        let mut b = SequenceState::new();
        b.update(make_event(200, &[false, true]));

        a.combine_in_place(&b);
        let events = a.finalize_events().unwrap();
        assert_eq!(events, vec![100, 200]);
    }

    #[test]
    fn test_events_no_pattern_set_error() {
        let mut state = SequenceState::new();
        state.update(make_event(100, &[true]));
        assert!(state.finalize_events().is_err());
    }

    // --- Session 11: DuckDB zero-initialized target combine tests ---

    #[test]
    fn test_combine_in_place_zero_target_propagates_pattern() {
        // DuckDB's segment tree: fresh target + configured source
        let mut target = SequenceState::new(); // zero-initialized
        let mut source = SequenceState::new();
        source.set_pattern("(?1)(?2)");
        source.update(make_event(100, &[true, false]));
        source.update(make_event(200, &[false, true]));

        target.combine_in_place(&source);
        assert_eq!(target.pattern_str.as_deref(), Some("(?1)(?2)"));
        assert!(target.finalize_match().unwrap());
    }

    #[test]
    fn test_combine_in_place_zero_target_chain_finalize() {
        let mut target = SequenceState::new();
        let mut s1 = SequenceState::new();
        s1.set_pattern("(?1).*(?2).*(?3)");
        s1.update(make_event(100, &[true, false, false]));

        let mut s2 = SequenceState::new();
        s2.update(make_event(200, &[false, true, false]));

        let mut s3 = SequenceState::new();
        s3.update(make_event(300, &[false, false, true]));

        target.combine_in_place(&s1);
        target.combine_in_place(&s2);
        target.combine_in_place(&s3);
        assert!(target.finalize_match().unwrap());
        assert_eq!(target.events.len(), 3);
    }

    #[test]
    fn test_nanos_time_constraint_and_combine_propagation() {
        let mut s1 = SequenceState::new();
        s1.timestamp_unit = TimestampUnit::Nanos;
        s1.set_pattern("(?1)(?t>=1)(?2)");
        s1.update(make_event(1, &[true, false]));

        let mut s2 = SequenceState::new();
        s2.timestamp_unit = TimestampUnit::Nanos;
        s2.update(make_event(1_000_000_000, &[false, true])); // 999_999_999 ns = 0 s

        let mut fresh = SequenceState::new();
        fresh.combine_in_place(&s1);
        fresh.combine_in_place(&s2);
        assert_eq!(fresh.timestamp_unit, TimestampUnit::Nanos);
        assert!(!fresh.finalize_match().unwrap());
        assert_eq!(fresh.finalize_count().unwrap(), 0);
        assert_eq!(fresh.finalize_events().unwrap(), vec![1]);

        // Adding a (?2) at 1_000_000_001 ns (exact 1_000_000_000 ns elapsed = 1 s) matches!
        let mut s3 = SequenceState::new();
        s3.timestamp_unit = TimestampUnit::Nanos;
        s3.update(make_event(1_000_000_001, &[false, true]));
        let mut combined = fresh.combine(&s3);
        assert_eq!(combined.timestamp_unit, TimestampUnit::Nanos);
        assert!(combined.finalize_match().unwrap());
        assert_eq!(combined.finalize_count().unwrap(), 1);
        assert_eq!(combined.finalize_events().unwrap(), vec![1, 1_000_000_001]);
    }

    #[test]
    fn test_combine_in_place_zero_target_count() {
        let mut target = SequenceState::new();
        let mut source = SequenceState::new();
        source.set_pattern("(?1)(?2)");
        source.update(make_event(100, &[true, false]));
        source.update(make_event(200, &[false, true]));
        source.update(make_event(300, &[true, false]));
        source.update(make_event(400, &[false, true]));

        target.combine_in_place(&source);
        assert_eq!(target.finalize_count().unwrap(), 2);
    }

    #[test]
    fn test_combine_in_place_zero_target_events() {
        let mut target = SequenceState::new();
        let mut source = SequenceState::new();
        source.set_pattern("(?1)(?2)");
        source.update(make_event(100, &[true, false]));
        source.update(make_event(200, &[false, true]));

        target.combine_in_place(&source);
        let events = target.finalize_events().unwrap();
        assert_eq!(events, vec![100, 200]);
    }

    // ── Coverage gap: finalize_events with complex patterns ──

    #[test]
    fn test_events_wildcard_plus_time_constraint() {
        // Pattern (?1).*(?t<=5)(?2): wildcard then time constraint.
        // Validates that time constraint is checked relative to (?1) match,
        // not to the wildcard-consumed events.
        let mut state = SequenceState::new();
        state.set_pattern("(?1).*(?t<=5)(?2)");
        state.update(make_event(0, &[true, false]));
        state.update(make_event(1_000_000, &[false, false])); // gap event consumed by .*
        state.update(make_event(3_000_000, &[false, true])); // 3s from (?1), within <=5
        let events = state.finalize_events().unwrap();
        assert_eq!(events, vec![0, 3_000_000]);
    }

    #[test]
    fn test_events_wildcard_plus_time_constraint_exceeds() {
        // Same pattern but time constraint exceeded → no match.
        let mut state = SequenceState::new();
        state.set_pattern("(?1).*(?t<=2)(?2)");
        state.update(make_event(0, &[true, false]));
        state.update(make_event(1_000_000, &[false, false])); // gap
        state.update(make_event(3_000_000, &[false, true])); // 3s > 2s → fails
        let events = state.finalize_events().unwrap();
        // No complete match: longest partial chain is (?1) at t=0.
        assert_eq!(events, vec![0]);
    }

    #[test]
    fn test_events_three_step_with_wildcards() {
        // (?1).*(?2).*(?3): three steps separated by wildcards.
        let mut state = SequenceState::new();
        state.set_pattern("(?1).*(?2).*(?3)");
        state.update(make_event(100, &[true, false, false]));
        state.update(make_event(200, &[false, false, false])); // gap
        state.update(make_event(300, &[false, true, false]));
        state.update(make_event(400, &[false, false, false])); // gap
        state.update(make_event(500, &[false, false, true]));
        let events = state.finalize_events().unwrap();
        assert_eq!(events, vec![100, 300, 500]);
    }

    #[test]
    fn test_combine_in_place_complex_pattern_events() {
        // Combine with wildcard pattern: events split across two states.
        let mut target = SequenceState::new();
        let mut s1 = SequenceState::new();
        s1.set_pattern("(?1).*(?2)");
        s1.update(make_event(100, &[true, false]));

        let mut s2 = SequenceState::new();
        s2.update(make_event(200, &[false, false])); // gap
        s2.update(make_event(300, &[false, true]));

        target.combine_in_place(&s1);
        target.combine_in_place(&s2);
        let events = target.finalize_events().unwrap();
        assert_eq!(events, vec![100, 300]);
    }

    #[test]
    fn test_combine_chain_three_states_events() {
        // Chain combine: target → s1 → s2 → s3 for three-step pattern.
        let mut target = SequenceState::new();

        let mut s1 = SequenceState::new();
        s1.set_pattern("(?1)(?2)(?3)");
        s1.update(make_event(100, &[true, false, false]));

        let mut s2 = SequenceState::new();
        s2.update(make_event(200, &[false, true, false]));

        let mut s3 = SequenceState::new();
        s3.update(make_event(300, &[false, false, true]));

        target.combine_in_place(&s1);
        target.combine_in_place(&s2);
        target.combine_in_place(&s3);
        let events = target.finalize_events().unwrap();
        assert_eq!(events, vec![100, 200, 300]);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn match_implies_count_at_least_one(
            num_events in 2..=30usize,
        ) {
            // If match returns true, count must be >= 1
            let mut match_state = SequenceState::new();
            match_state.set_pattern("(?1)(?2)");
            let mut count_state = SequenceState::new();
            count_state.set_pattern("(?1)(?2)");

            for i in 0..num_events {
                let bitmask = 1u32 << (i % 2);
                let event = Event::new(i64::try_from(i).unwrap(), bitmask);
                match_state.update(event);
                count_state.update(event);
            }

            let matched = match_state.finalize_match().unwrap();
            let count = count_state.finalize_count().unwrap();

            if matched {
                prop_assert!(count >= 1);
            } else {
                prop_assert_eq!(count, 0);
            }
        }

        #[test]
        fn all_false_events_are_not_stored(
            num_events in 0..=50usize,
        ) {
            let mut state = SequenceState::new();
            state.set_pattern("(?1)");
            for i in 0..num_events {
                state.update(Event::new(i64::try_from(i).unwrap(), 0u32)); // all conditions false
            }
            // `update` drops events no `(?N)` step can use, so none are kept
            // and nothing can match.
            prop_assert!(state.events.is_empty());
            prop_assert!(!state.finalize_match().unwrap());
        }

        // --- 32-condition property tests ---

        #[test]
        fn high_condition_indices_match(
            cond_idx in 8..=31usize,
            num_events in 2..=20usize,
        ) {
            // Pattern (?N) where N is a high condition index (9-32, 1-indexed)
            let pattern = format!("(?{})", cond_idx + 1);
            let mut state = SequenceState::new();
            state.set_pattern(&pattern);
            for i in 0..num_events {
                let bitmask = 1u32 << cond_idx;
                state.update(Event::new(i64::try_from(i).unwrap(), bitmask));
            }
            // Should match since all events satisfy the condition
            let matched = state.finalize_match().unwrap();
            prop_assert!(matched);
        }

        #[test]
        fn high_condition_pair_match(
            cond_a in 8..=30usize,
        ) {
            // Two consecutive high-index conditions: (?A)(?B)
            let cond_b = cond_a + 1;
            let pattern = format!("(?{})(?{})", cond_a + 1, cond_b + 1);
            let mut state = SequenceState::new();
            state.set_pattern(&pattern);

            // First event satisfies condition A
            state.update(Event::new(100, 1u32 << cond_a));
            // Second event satisfies condition B
            state.update(Event::new(200, 1u32 << cond_b));

            let matched = state.finalize_match().unwrap();
            prop_assert!(matched);
        }

        #[test]
        fn condition_32_boundary_no_match(
            num_events in 1..=10usize,
        ) {
            // (?32) requires condition index 31 (0-indexed). Events with only
            // condition 0 set should NOT match.
            let mut state = SequenceState::new();
            state.set_pattern("(?32)");
            for i in 0..num_events {
                state.update(Event::new(i64::try_from(i).unwrap(), 1u32)); // only bit 0
            }
            let matched = state.finalize_match().unwrap();
            prop_assert!(!matched);
        }
    }

    #[test]
    fn interned_pattern_slot_combine_short_circuits_and_direct_events_push() {
        use crate::pattern::executor::intern_pattern;

        let compiled = parse_pattern("(?1)(?t>=1)(?2)").unwrap();
        let (slot, _) = intern_pattern("(?1)(?t>=1)(?2)", &compiled).unwrap();
        assert_ne!(slot, 0);

        // Combine interned states without any Arc allocation (Nanos unit too).
        let mut a = SequenceState::new();
        a.pattern_slot = slot;
        a.timestamp_unit = TimestampUnit::Nanos;
        a.update(Event::new(1, 0b01));

        let mut b = SequenceState::new();
        b.pattern_slot = slot;
        b.timestamp_unit = TimestampUnit::Nanos;
        b.update(Event::new(1_000_000_001, 0b10));

        let mut combined_copy = a.combine(&b);
        assert!(combined_copy.has_pattern());
        assert!(combined_copy.pattern_str.is_none());
        assert_eq!(combined_copy.pattern_text(), Some("(?1)(?t>=1)(?2)"));
        assert!(combined_copy.finalize_match_ffi().unwrap());
        assert_eq!(combined_copy.finalize_count_ffi().unwrap(), 1);

        let mut fresh = SequenceState::new();
        fresh.combine_in_place(&a);
        fresh.combine_in_place(&b);
        assert_eq!(fresh.pattern_slot, slot);
        assert!(fresh.pattern_str.is_none());
        let mut ev_buf = Vec::new();
        fresh.finalize_events_into(&mut ev_buf, true).unwrap();
        assert_eq!(ev_buf, vec![1, 1_000_000_001]);

        // O(1) short-circuit: missing required condition / fewer events than
        // min_events (single event with both bits set cannot fill two steps).
        let mut one_ev = SequenceState::new();
        one_ev.pattern_slot = slot;
        one_ev.update(Event::new(10, 0b11));
        assert!(!one_ev.finalize_match_ffi().unwrap());
        assert_eq!(one_ev.finalize_count_ffi().unwrap(), 0);

        // O(1) short-circuit on sequence_match_events when first_cond_bit is
        // absent, and non-empty result when pattern starts with `.` (.(?1)).
        let mut missing_first = SequenceState::new();
        missing_first.pattern_slot = slot;
        missing_first.update(Event::new(10, 0b10));
        missing_first.update(Event::new(20, 0b10));
        missing_first
            .finalize_events_into(&mut ev_buf, true)
            .unwrap();
        assert_eq!(ev_buf, Vec::<i64>::new());

        let dot_compiled = parse_pattern(".(?1)").unwrap();
        let (dot_slot, _) = intern_pattern(".(?1)", &dot_compiled).unwrap();
        let mut dot_state = SequenceState::new();
        dot_state.pattern_slot = dot_slot;
        dot_state.update(Event::new(10, 0b10));
        dot_state.update(Event::new(20, 0b01));
        dot_state.finalize_events_into(&mut ev_buf, true).unwrap();
        assert_eq!(ev_buf, vec![20]);

        // `.*` matches empty and counts every event when non-empty.
        let any_compiled = parse_pattern(".*").unwrap();
        let (any_slot, _) = intern_pattern(".*", &any_compiled).unwrap();
        let mut any_empty = SequenceState::new();
        any_empty.pattern_slot = any_slot;
        assert!(any_empty.finalize_match_ffi().unwrap());
        assert_eq!(any_empty.finalize_count_ffi().unwrap(), 0);
        any_empty.update(Event::new(1, 0b01));
        any_empty.update(Event::new(2, 0b01));
        assert_eq!(any_empty.finalize_count_ffi().unwrap(), 2);

        // Direct mutation of `pub events` bypassing `update()` still works via
        // public `finalize_match()` / `finalize_count()` / `finalize_events()`.
        let mut direct = SequenceState::new();
        direct.set_pattern("(?1).*(?2)");
        direct.events.push(Event::new(100, 0b01));
        direct.events.push(Event::new(200, 0b10));
        assert_eq!(direct.seen_conditions, 0);
        assert!(direct.finalize_match().unwrap());
        assert_eq!(direct.finalize_count().unwrap(), 1);
        assert_eq!(direct.finalize_events().unwrap(), vec![100, 200]);
    }
}
