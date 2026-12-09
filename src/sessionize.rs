// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! `sessionize` — Window function that assigns monotonically increasing session IDs.
//!
//! A new session starts when the gap between consecutive rows (ordered by timestamp)
//! exceeds a configurable threshold.
//!
//! # SQL Usage
//!
//! ```sql
//! SELECT user_id, event_time,
//!   sessionize(event_time, INTERVAL '30 minutes') OVER (
//!     PARTITION BY user_id ORDER BY event_time
//!   ) as session_id
//! FROM events
//! ```
//!
//! # Implementation
//!
//! Implemented as a `DuckDB` aggregate function that works as a window function
//! via `DuckDB`'s segment tree machinery. The state tracks:
//!
//! - `first_ts`: Earliest timestamp in this segment
//! - `last_ts`: Latest timestamp in this segment
//! - `boundaries`: Number of gaps in this segment that exceed the threshold
//!   (the session ID is `boundaries + 1`)
//! - `threshold_us`: Gap threshold in microseconds
//!
//! # Ordering contract
//!
//! Rows must arrive in ascending timestamp order, which `ORDER BY ts` in the
//! window gives. The gap check is exact for gaps up to twice `i64::MAX`
//! (`DuckDB`'s `±infinity`), which it achieves by reading `later - earlier` as
//! an unsigned number; a descending order therefore reads every gap as huge and
//! opens a session per row, and an unordered `GROUP BY` gives unspecified
//! counts. A plain aggregate (`GROUP BY`) is not ordered by `DuckDB` and its
//! result depends on scan order and thread count; use the window form. The
//! FFI `update` therefore rejects a row whose timestamp is below the previous
//! row's in the same state, and the FFI `combine` a source that starts before
//! its target ends (an error, not a wrong answer);
//! [`SessionizeBoundaryState::update`] and [`SessionizeBoundaryState::combine`]
//! themselves do not check.
//!
//! The `combine` operation is O(1) — it merges two adjacent segments by checking
//! if the gap between `left.last_ts` and `right.first_ts` exceeds the threshold.
//! This enables O(n log n) windowed evaluation via segment trees.

use crate::common::timestamp::TimestampUnit;

/// Sessionize state tracking session BOUNDARIES (gaps exceeding threshold).
///
/// `boundaries` counts the number of gaps within this segment that exceed
/// the threshold. The total number of sessions is `boundaries + 1` for non-empty data.
///
/// The `current_row_null` flag tracks whether the rightmost row in this segment
/// had a `NULL` timestamp. In `DuckDB`'s segment tree window evaluation, the rightmost
/// leaf in the frame is the current row. When this flag is set, `finalize` signals
/// that the output should be `NULL` (handled in the FFI layer).
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct SessionizeBoundaryState {
    /// Earliest timestamp in this segment (ticks in [`timestamp_unit`](Self::timestamp_unit)
    /// since epoch); meaningful only when `has_valid_ts` is `true`.
    first_ts: i64,
    /// Latest timestamp in this segment (ticks in [`timestamp_unit`](Self::timestamp_unit)
    /// since epoch); meaningful only when `has_valid_ts` is `true`.
    last_ts: i64,
    /// Number of session BOUNDARIES (gaps exceeding threshold) in this segment.
    pub boundaries: i64,
    /// Gap threshold in microseconds, as set for the row being added.
    pub threshold_us: i64,
    /// Gap threshold of this segment's first row (microseconds). A row starts
    /// a new session when its gap to the previous row exceeds the row's own
    /// threshold, so the boundary between two combined segments is judged by
    /// the right segment's first row.
    pub first_threshold_us: i64,
    /// Whether `first_ts` and `last_ts` hold valid timestamps (packs two
    /// `Option<i64>`s into `2 * i64 + bool`, shrinking the struct from 64 B to
    /// 48 B so `FfiState<SessionizeBoundaryState>` fits in a single 64-byte
    /// cache line).
    has_valid_ts: bool,
    /// Whether the rightmost row in this segment had a `NULL` timestamp or
    /// `NULL` gap. Used by the FFI finalize to emit `NULL` for such rows.
    pub current_row_null: bool,
    /// Whether this state has observed at least one row (valid or `NULL`).
    /// Makes [`SessionizeBoundaryState::new`] a true two-sided monoid identity
    /// so combining a non-empty segment with an empty segment never overwrites
    /// `current_row_null`.
    pub has_rows: bool,
    /// Unit of timestamps stored in [`first_ts()`](Self::first_ts()) and
    /// [`last_ts()`](Self::last_ts()) (`Micros` for `TIMESTAMP`/`TIMESTAMPTZ`,
    /// `Nanos` for `TIMESTAMP_NS`/`TIMESTAMPTZ_NS`). Fits in the trailing
    /// struct padding (0 extra bytes).
    pub timestamp_unit: TimestampUnit,
}

impl SessionizeBoundaryState {
    /// Creates a new empty state (the two-sided identity of [`combine`](Self::combine)).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            first_ts: 0,
            last_ts: 0,
            boundaries: 0,
            threshold_us: 0,
            first_threshold_us: 0,
            has_valid_ts: false,
            current_row_null: false,
            has_rows: false,
            timestamp_unit: TimestampUnit::Micros,
        }
    }

    /// Earliest timestamp in this segment (ticks in
    /// [`timestamp_unit`](Self::timestamp_unit) since epoch), or `None` if no
    /// non-`NULL` timestamp has been observed.
    #[must_use]
    #[inline]
    pub const fn first_ts(&self) -> Option<i64> {
        if self.has_valid_ts {
            Some(self.first_ts)
        } else {
            None
        }
    }

    /// Latest timestamp in this segment (ticks in
    /// [`timestamp_unit`](Self::timestamp_unit) since epoch), or `None` if no
    /// non-`NULL` timestamp has been observed.
    #[must_use]
    #[inline]
    pub const fn last_ts(&self) -> Option<i64> {
        if self.has_valid_ts {
            Some(self.last_ts)
        } else {
            None
        }
    }

    /// Returns `true` if this state has not observed any row (valid or `NULL`).
    #[inline]
    const fn is_empty(&self) -> bool {
        !self.has_rows && !self.has_valid_ts && !self.current_row_null
    }

    /// Marks this state as representing a `NULL`-timestamp or `NULL`-gap row.
    ///
    /// Called from the FFI layer when the current row's timestamp or gap is
    /// `NULL`. The flag propagates through `combine` so that the rightmost
    /// non-empty segment's `NULL` status is preserved.
    #[inline]
    pub fn mark_null_row(&mut self) {
        self.has_rows = true;
        self.current_row_null = true;
    }

    /// Updates the state with a single non-`NULL` timestamp.
    #[inline]
    pub fn update(&mut self, timestamp_us: i64) {
        self.has_rows = true;
        self.current_row_null = false;
        if !self.has_valid_ts {
            self.has_valid_ts = true;
            self.first_ts = timestamp_us;
            self.last_ts = timestamp_us;
            self.first_threshold_us = self.threshold_us;
            return;
        }
        let prev = self.last_ts;
        // Overflow-exact gap check under the window ORDER BY
        // contract (non-decreasing timestamps): the true gap — up to
        // 2*i64::MAX with DuckDB's ±infinity timestamps — fits in
        // u64, and two's-complement wrapping_sub reinterpreted as u64
        // IS that gap. Guarding `timestamp_us >= prev` and negative
        // `threshold_us` keeps direct Rust callers safe from wraparound.
        let threshold = self.timestamp_unit.micros_to_ticks_u64(self.threshold_us);
        if timestamp_us >= prev && timestamp_us.wrapping_sub(prev).cast_unsigned() > threshold {
            self.boundaries = self.boundaries.saturating_add(1);
        }
        if timestamp_us > prev {
            self.last_ts = timestamp_us;
        }
        if timestamp_us < self.first_ts {
            self.first_ts = timestamp_us;
            self.first_threshold_us = self.threshold_us;
        }
    }

    /// Combines `other` (the right / later adjacent segment) into `self` in
    /// place in O(1) time.
    ///
    /// [`SessionizeBoundaryState::new`] is both a left and right identity, and
    /// for two non-empty segments `other` supplies `current_row_null` while the
    /// cross-segment gap is checked between `self.last_ts()` and
    /// `other.first_ts()`.
    #[inline]
    pub fn combine_in_place(&mut self, other: &Self) {
        if other.is_empty() {
            return;
        }
        if self.is_empty() {
            *self = *other;
            return;
        }
        let timestamp_unit = self.timestamp_unit.combine(other.timestamp_unit);
        if !self.has_valid_ts {
            *self = Self {
                has_rows: true,
                timestamp_unit,
                ..*other
            };
            return;
        }
        self.has_rows = true;
        self.timestamp_unit = timestamp_unit;
        if !other.has_valid_ts {
            // `other` is a non-empty all-NULL segment — propagate its null flag.
            self.current_row_null = other.current_row_null;
            return;
        }
        let cross_boundary = if other.first_ts < self.last_ts {
            0
        } else {
            let threshold = timestamp_unit.micros_to_ticks_u64(other.first_threshold_us);
            i64::from(other.first_ts.wrapping_sub(self.last_ts).cast_unsigned() > threshold)
        };
        self.last_ts = other.last_ts;
        self.boundaries = self
            .boundaries
            .saturating_add(other.boundaries)
            .saturating_add(cross_boundary);
        self.threshold_us = other.threshold_us;
        self.current_row_null = other.current_row_null;
    }

    /// Combines two states representing adjacent ordered segments.
    ///
    /// O(1) monoid operation: [`SessionizeBoundaryState::new`] is both a left
    /// and right identity, and for two non-empty segments `other` (the right /
    /// later segment) supplies `current_row_null` while the cross-segment gap
    /// is checked between `self.last_ts()` and `other.first_ts()`.
    #[must_use]
    #[inline]
    pub fn combine(&self, other: &Self) -> Self {
        let mut out = *self;
        out.combine_in_place(other);
        out
    }

    /// Returns the session ID: boundaries + 1 for non-empty data, 0 for empty.
    #[must_use]
    pub const fn finalize(&self) -> i64 {
        if self.has_valid_ts {
            self.boundaries.saturating_add(1)
        } else {
            0
        }
    }
}

impl Default for SessionizeBoundaryState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod boundary_tests {
    use super::*;

    #[test]
    fn combine_judges_infinite_gap_like_update() {
        // A gap from -infinity to +infinity (about 2^64 microseconds) exceeds
        // even an i64::MAX threshold. update() computes it exactly in u64;
        // combine used saturating i64 arithmetic and missed the boundary.
        let threshold = i64::MAX;
        let mut sequential = SessionizeBoundaryState::new();
        sequential.threshold_us = threshold;
        sequential.update(-i64::MAX);
        sequential.update(i64::MAX);

        let mut left = SessionizeBoundaryState::new();
        left.threshold_us = threshold;
        left.update(-i64::MAX);
        let mut right = SessionizeBoundaryState::new();
        right.threshold_us = threshold;
        right.update(i64::MAX);

        assert_eq!(sequential.finalize(), 2);
        assert_eq!(left.combine(&right).finalize(), sequential.finalize());
    }

    #[test]
    fn combine_judges_boundary_by_right_segment_threshold() {
        // Rows 0 s (gap 0) and 5 s (gap 10 s): the second row's own gap
        // keeps it in the first session, sequentially and when combined.
        let mut sequential = SessionizeBoundaryState::new();
        sequential.threshold_us = 0;
        sequential.update(0);
        sequential.threshold_us = 10_000_000;
        sequential.update(5_000_000);

        let mut left = SessionizeBoundaryState::new();
        left.threshold_us = 0;
        left.update(0);
        let mut right = SessionizeBoundaryState::new();
        right.threshold_us = 10_000_000;
        right.update(5_000_000);

        assert_eq!(sequential.finalize(), 1);
        assert_eq!(left.combine(&right).finalize(), 1);
    }

    #[test]
    fn test_empty_state() {
        let state = SessionizeBoundaryState::new();
        assert_eq!(state.finalize(), 0);
    }

    #[test]
    fn test_single_event() {
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 1_800_000_000;
        state.update(1_000_000);
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_two_events_same_session() {
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 1_800_000_000; // 30 min
        state.update(0);
        state.update(600_000_000); // 10 min gap
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_two_events_different_sessions() {
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 1_800_000_000; // 30 min
        state.update(0);
        state.update(2_000_000_000); // 33+ min gap
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_three_sessions() {
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 60_000_000; // 1 min
        state.update(0);
        state.update(30_000_000); // same session
        state.update(120_000_000); // new session (90s > 60s)
        state.update(150_000_000); // same session
        state.update(300_000_000); // new session (150s > 60s)
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_gap_exactly_at_threshold() {
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 60_000_000;
        state.update(0);
        state.update(60_000_000); // exactly 60s = threshold, NOT exceeded
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_gap_just_over_threshold() {
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 60_000_000;
        state.update(0);
        state.update(60_000_001); // 1us over threshold
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_combine_both_empty() {
        let a = SessionizeBoundaryState::new();
        let b = SessionizeBoundaryState::new();
        assert_eq!(a.combine(&b).finalize(), 0);
    }

    #[test]
    fn test_combine_left_empty() {
        let a = SessionizeBoundaryState::new();
        let mut b = SessionizeBoundaryState::new();
        b.threshold_us = 1_000_000;
        b.update(100);
        assert_eq!(a.combine(&b).finalize(), 1);
    }

    #[test]
    fn test_combine_no_boundary() {
        let mut a = SessionizeBoundaryState::new();
        a.threshold_us = 1_000_000; // 1 second
        a.update(0);

        let mut b = SessionizeBoundaryState::new();
        b.threshold_us = 1_000_000;
        b.update(500_000); // 0.5s gap, within threshold

        let combined = a.combine(&b);
        // boundaries: 0 + 0 + 0 (no cross boundary) = 0
        // sessions: 0 + 1 = 1
        assert_eq!(combined.finalize(), 1);
    }

    #[test]
    fn test_combine_with_boundary() {
        let mut a = SessionizeBoundaryState::new();
        a.threshold_us = 1_000_000; // 1 second
        a.update(0);

        let mut b = SessionizeBoundaryState::new();
        b.threshold_us = 1_000_000;
        b.update(2_000_000); // 2s gap, exceeds threshold

        let combined = a.combine(&b);
        // boundaries: 0 + 0 + 1 (cross boundary) = 1
        // sessions: 1 + 1 = 2
        assert_eq!(combined.finalize(), 2);
    }

    #[test]
    fn test_combine_complex() {
        // Segment A: events at t=0, t=30s (same session, threshold=60s)
        let mut a = SessionizeBoundaryState::new();
        a.threshold_us = 60_000_000; // 60s
        a.update(0);
        a.update(30_000_000);
        assert_eq!(a.boundaries, 0);

        // Segment B: events at t=120s, t=150s (same session within B)
        let mut b = SessionizeBoundaryState::new();
        b.threshold_us = 60_000_000;
        b.update(120_000_000);
        b.update(150_000_000);
        assert_eq!(b.boundaries, 0);

        // Cross boundary: 120s - 30s = 90s > 60s → new session
        let combined = a.combine(&b);
        assert_eq!(combined.boundaries, 1);
        assert_eq!(combined.finalize(), 2);
        assert_eq!(combined.first_ts(), Some(0));
        assert_eq!(combined.last_ts(), Some(150_000_000));
    }

    #[test]
    fn test_combine_is_associative() {
        // Events: 0, 30s, 120s, 150s, 300s (threshold 60s)
        // Expected: 3 sessions: [0,30s], [120s,150s], [300s]

        let mut s1 = SessionizeBoundaryState::new();
        s1.threshold_us = 60_000_000;
        s1.update(0);

        let mut s2 = SessionizeBoundaryState::new();
        s2.threshold_us = 60_000_000;
        s2.update(30_000_000);

        let mut s3 = SessionizeBoundaryState::new();
        s3.threshold_us = 60_000_000;
        s3.update(120_000_000);

        let mut s4 = SessionizeBoundaryState::new();
        s4.threshold_us = 60_000_000;
        s4.update(150_000_000);

        let mut s5 = SessionizeBoundaryState::new();
        s5.threshold_us = 60_000_000;
        s5.update(300_000_000);

        // Left-to-right: ((((s1 + s2) + s3) + s4) + s5)
        let lr = s1.combine(&s2).combine(&s3).combine(&s4).combine(&s5);
        assert_eq!(lr.finalize(), 3);

        // Right-to-left: (s1 + (s2 + (s3 + (s4 + s5))))
        let rl = s1.combine(&s2.combine(&s3.combine(&s4.combine(&s5))));
        assert_eq!(rl.finalize(), 3);

        // Tree-style: ((s1 + s2) + (s3 + (s4 + s5)))
        let tree = s1.combine(&s2).combine(&s3.combine(&s4.combine(&s5)));
        assert_eq!(tree.finalize(), 3);
    }

    #[test]
    fn test_threshold_zero() {
        // With threshold=0, every event with ANY gap starts a new session
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 0;
        state.update(0);
        state.update(1); // 1us > 0 → new session
        state.update(2); // 1us > 0 → new session
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_threshold_zero_same_timestamp() {
        // With threshold=0, same timestamps do NOT create new sessions (0 is not > 0)
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 0;
        state.update(100);
        state.update(100);
        state.update(100);
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_duplicate_timestamps() {
        // Multiple events at the same timestamp should not create new sessions
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 60_000_000; // 1 minute
        state.update(1_000_000);
        state.update(1_000_000);
        state.update(1_000_000);
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_duplicate_timestamps_then_gap() {
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 60_000_000; // 1 minute
        state.update(0);
        state.update(0);
        state.update(0);
        state.update(120_000_000); // 2 minutes later → new session
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_combine_threshold_zero_boundary() {
        let mut a = SessionizeBoundaryState::new();
        a.threshold_us = 0;
        a.update(0);

        let mut b = SessionizeBoundaryState::new();
        b.threshold_us = 0;
        b.update(0); // same timestamp, no boundary

        let combined = a.combine(&b);
        assert_eq!(combined.finalize(), 1);
    }

    #[test]
    fn test_combine_threshold_zero_with_gap() {
        let mut a = SessionizeBoundaryState::new();
        a.threshold_us = 0;
        a.update(0);

        let mut b = SessionizeBoundaryState::new();
        b.threshold_us = 0;
        b.update(1); // 1us > 0 → boundary

        let combined = a.combine(&b);
        assert_eq!(combined.finalize(), 2);
    }

    #[test]
    fn test_large_timestamps() {
        // Test with timestamps near i64::MAX to ensure no overflow in comparisons
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 1_000;
        state.update(i64::MAX - 2000);
        state.update(i64::MAX - 1000);
        assert_eq!(state.finalize(), 1); // 1000 gap, not > threshold
    }

    // --- Mutation testing coverage ---

    #[test]
    fn test_first_ts_tracks_minimum() {
        // Covers: replace < with == / > / <= in first_ts tracking
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 1_000_000_000; // large threshold, no boundaries
        state.update(500);
        state.update(100); // earlier timestamp
        state.update(300);
        assert_eq!(state.first_ts(), Some(100)); // must be the minimum
        assert_eq!(state.last_ts(), Some(500)); // must be the maximum
    }

    #[test]
    fn test_last_ts_tracks_maximum() {
        // Covers: replace > with >= in last_ts tracking
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 1_000_000_000;
        state.update(100);
        state.update(100); // same timestamp — last_ts should not change to "equal"
        assert_eq!(state.last_ts(), Some(100));
        state.update(200);
        assert_eq!(state.last_ts(), Some(200));
    }

    #[test]
    fn test_boundary_strictly_greater_than_threshold() {
        // Covers: replace > with >= in boundary detection
        // Gap exactly at threshold should NOT create boundary
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 100;
        state.update(0);
        state.update(100); // gap = 100, NOT > 100
        assert_eq!(state.boundaries, 0);
        assert_eq!(state.finalize(), 1);

        state.update(201); // gap = 101, > 100
        assert_eq!(state.boundaries, 1);
        assert_eq!(state.finalize(), 2);
    }

    // --- Session 4: Mutation-killing tests ---

    #[test]
    fn test_combine_map_or_zero_when_self_has_no_last_ts() {
        // Kills mutant: replacing map_or(0, ...) with map_or(1, ...) in combine.
        // When self.last_ts is None, no boundary should be counted from the gap.
        let a = SessionizeBoundaryState::new(); // no timestamps at all
        let mut b = SessionizeBoundaryState::new();
        b.threshold_us = 100;
        b.update(200);

        let combined = a.combine(&b);
        // a has no data, b has one event → no boundary from the join
        assert_eq!(combined.boundaries, 0);
        assert_eq!(combined.finalize(), 1);
    }

    #[test]
    fn test_combine_last_ts_takes_other_over_self() {
        // Kills mutant: reversing or(self, other) to or(other, self) in last_ts merge.
        // When both have values, other.last_ts (later segment) should be preferred.
        let mut a = SessionizeBoundaryState::new();
        a.threshold_us = 1_000_000;
        a.update(100);
        a.update(200); // a.last_ts = 200

        let mut b = SessionizeBoundaryState::new();
        b.threshold_us = 1_000_000;
        b.update(500); // b.last_ts = 500

        let combined = a.combine(&b);
        assert_eq!(combined.last_ts(), Some(500)); // must be b's, not a's
    }

    #[test]
    fn test_combine_first_ts_takes_self_over_other() {
        // Kills mutant: reversing or(self, other) for first_ts.
        // When both have values, the minimum should be selected.
        let mut a = SessionizeBoundaryState::new();
        a.threshold_us = 1_000_000;
        a.update(100); // a.first_ts = 100

        let mut b = SessionizeBoundaryState::new();
        b.threshold_us = 1_000_000;
        b.update(500); // b.first_ts = 500

        let combined = a.combine(&b);
        assert_eq!(combined.first_ts(), Some(100)); // must be a's (earlier)
    }

    #[test]
    fn test_finalize_with_no_timestamps_returns_zero() {
        // Kills mutant: changing finalize return value for empty state.
        let state = SessionizeBoundaryState::new();
        assert_eq!(state.finalize(), 0);
    }

    // --- Session 11: DuckDB zero-initialized target combine tests ---
    // DuckDB's segment tree creates fresh zero-initialized target states
    // and combines source states into them. These tests verify that the
    // combine() method correctly propagates threshold_us and all fields
    // when the target (self) is zero-initialized.

    #[test]
    fn test_combine_zero_target_propagates_threshold() {
        // Simulate DuckDB's combine: zero-initialized target + configured source
        let target = SessionizeBoundaryState::new(); // zero-initialized
        let mut source = SessionizeBoundaryState::new();
        source.threshold_us = 60_000_000; // 1 minute
        source.update(0);
        source.update(30_000_000); // same session
        source.update(120_000_000); // new session

        let combined = target.combine(&source);
        // Must propagate threshold from source (via clone in None branch)
        assert_eq!(combined.threshold_us, 60_000_000);
        assert_eq!(combined.finalize(), 2); // 2 sessions
    }

    #[test]
    fn test_combine_zero_target_then_chain() {
        // Zero target combined with source, then combined with another source
        let target = SessionizeBoundaryState::new();
        let mut s1 = SessionizeBoundaryState::new();
        s1.threshold_us = 100_000;
        s1.update(0);
        s1.update(50_000); // same session

        let mut s2 = SessionizeBoundaryState::new();
        s2.threshold_us = 100_000;
        s2.update(200_000); // 150k gap from s1.last_ts, > threshold

        let combined = target.combine(&s1).combine(&s2);
        assert_eq!(combined.threshold_us, 100_000);
        assert_eq!(combined.finalize(), 2);
    }

    #[test]
    fn test_combine_both_zero_targets() {
        // Two zero-initialized states combined should remain empty
        let a = SessionizeBoundaryState::new();
        let b = SessionizeBoundaryState::new();
        let combined = a.combine(&b);
        assert_eq!(combined.threshold_us, 0);
        assert_eq!(combined.finalize(), 0);
    }

    #[test]
    fn test_combine_source_right_propagates() {
        // Source on the right (other) should propagate when target (self) is empty
        let target = SessionizeBoundaryState::new();
        let mut source = SessionizeBoundaryState::new();
        source.threshold_us = 500_000;
        source.update(1_000);

        let combined = target.combine(&source);
        assert_eq!(combined.threshold_us, 500_000);
        assert_eq!(combined.first_ts(), Some(1_000));
        assert_eq!(combined.last_ts(), Some(1_000));
        assert_eq!(combined.finalize(), 1);
    }

    // --- NULL timestamp tracking tests ---
    // DuckDB window function evaluation: for ROWS BETWEEN UNBOUNDED PRECEDING AND
    // CURRENT ROW, the current row is the rightmost leaf. When the current row has
    // a NULL timestamp, the output should be NULL. The current_row_null flag tracks
    // this through the segment tree combine chain.

    #[test]
    fn test_mark_null_row() {
        let mut state = SessionizeBoundaryState::new();
        assert!(!state.current_row_null);
        state.mark_null_row();
        assert!(state.current_row_null);
        // Timestamps remain unset
        assert!(state.first_ts().is_none());
        assert!(state.last_ts().is_none());
    }

    #[test]
    fn test_update_clears_null_flag() {
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 1_000_000;
        state.mark_null_row();
        assert!(state.current_row_null);
        state.update(100);
        assert!(!state.current_row_null);
    }

    #[test]
    fn test_combine_null_right_propagates_flag() {
        // Simulates: [ts1, ts2, NULL] — frame for NULL row
        // Left segment: two non-null timestamps
        let mut left = SessionizeBoundaryState::new();
        left.threshold_us = 1_800_000_000;
        left.update(0);
        left.update(300_000_000);
        assert!(!left.current_row_null);

        // Right segment: NULL timestamp leaf
        let mut right = SessionizeBoundaryState::new();
        right.mark_null_row();
        assert!(right.current_row_null);

        let combined = left.combine(&right);
        // Data from left is preserved
        assert_eq!(combined.first_ts(), Some(0));
        assert_eq!(combined.last_ts(), Some(300_000_000));
        assert_eq!(combined.boundaries, 0);
        // But null flag from right propagates
        assert!(combined.current_row_null);
    }

    #[test]
    fn test_combine_non_null_right_clears_flag() {
        // Simulates: [NULL, ts1] — frame for ts1 row
        let mut left = SessionizeBoundaryState::new();
        left.timestamp_unit = TimestampUnit::Nanos;
        left.mark_null_row();

        let mut right = SessionizeBoundaryState::new();
        right.threshold_us = 1_000_000;
        right.update(100);
        assert!(!right.current_row_null);

        let combined = left.combine(&right);
        // Left has no valid timestamps, so result takes right's timestamps while
        // preserving left's Nanos unit and `has_rows`.
        assert_eq!(combined.first_ts(), Some(100));
        assert!(!combined.current_row_null);
        assert!(combined.has_rows);
        assert_eq!(combined.timestamp_unit, TimestampUnit::Nanos);

        // Out-of-order direct combine (`other.first_ts < self.last_ts`) does not
        // wrap around to add a bogus cross-segment boundary.
        let mut later = SessionizeBoundaryState::new();
        later.threshold_us = 10;
        later.update(1_000);
        let mut earlier = SessionizeBoundaryState::new();
        earlier.threshold_us = 10;
        earlier.update(100);
        later.combine_in_place(&earlier);
        assert_eq!(later.boundaries, 0);
    }

    #[test]
    fn test_combine_three_segments_null_middle() {
        // Simulates: [ts1, NULL, ts2] — segment tree evaluation
        let mut s1 = SessionizeBoundaryState::new();
        s1.threshold_us = 1_800_000_000;
        s1.update(0);

        let mut s2 = SessionizeBoundaryState::new();
        s2.mark_null_row();

        let mut s3 = SessionizeBoundaryState::new();
        s3.threshold_us = 1_800_000_000;
        s3.update(300_000_000);

        // For row 0 (ts1): frame is [s1] → not null
        assert!(!s1.current_row_null);
        assert_eq!(s1.finalize(), 1);

        // For row 1 (NULL): frame is [s1, s2] → null flag from s2
        let frame_1 = s1.combine(&s2);
        assert!(frame_1.current_row_null);

        // For row 2 (ts2): frame is [s1, s2, s3] → not null (s3 clears it)
        let frame_2 = s1.combine(&s2).combine(&s3);
        assert!(!frame_2.current_row_null);
        assert_eq!(frame_2.finalize(), 1); // 300ms < 30min, same session
    }

    #[test]
    fn test_combine_null_with_null() {
        // Two consecutive NULL rows
        let mut a = SessionizeBoundaryState::new();
        a.mark_null_row();
        let mut b = SessionizeBoundaryState::new();
        b.mark_null_row();

        let combined = a.combine(&b);
        assert!(combined.current_row_null);
        assert!(combined.first_ts().is_none());
    }

    #[test]
    fn test_combine_data_then_null_then_data() {
        // Verifies: [data, null, data] with segment tree combine
        let mut d1 = SessionizeBoundaryState::new();
        d1.threshold_us = 100;
        d1.update(10);

        let mut null_leaf = SessionizeBoundaryState::new();
        null_leaf.mark_null_row();

        let mut d2 = SessionizeBoundaryState::new();
        d2.threshold_us = 100;
        d2.update(20);

        // Left-to-right: ((d1 + null) + d2)
        let lr = d1.combine(&null_leaf).combine(&d2);
        assert!(!lr.current_row_null); // d2 is rightmost, not null
        assert_eq!(lr.first_ts(), Some(10));
        assert_eq!(lr.last_ts(), Some(20));

        // Right-to-left: (d1 + (null + d2))
        let rl = d1.combine(&null_leaf.combine(&d2));
        assert!(!rl.current_row_null);
        assert_eq!(rl.first_ts(), Some(10));
        assert_eq!(rl.last_ts(), Some(20));
    }

    #[test]
    fn test_new_state_not_null() {
        // A freshly initialized state is NOT a null row — it's "no data yet"
        let state = SessionizeBoundaryState::new();
        assert!(!state.current_row_null);
        assert!(!state.has_rows);
    }

    #[test]
    fn test_empty_state_is_two_sided_monoid_identity_even_with_null_row() {
        // CORR-1 regression: combining a segment ending in a NULL row with an
        // empty state must preserve `current_row_null = true` (right identity).
        let empty = SessionizeBoundaryState::new();
        let mut null_row = SessionizeBoundaryState::new();
        null_row.mark_null_row();
        assert!(null_row.combine(&empty).current_row_null);
        assert!(empty.combine(&null_row).current_row_null);

        let mut data_then_null = SessionizeBoundaryState::new();
        data_then_null.threshold_us = 1_000_000;
        data_then_null.update(100);
        data_then_null.mark_null_row();
        let combined = data_then_null.combine(&empty);
        assert!(combined.current_row_null);
        assert_eq!(combined.first_ts(), Some(100));
        assert_eq!(combined.last_ts(), Some(100));
        assert_eq!(combined.finalize(), 1);
    }

    #[test]
    fn test_boundaries_saturate_on_extreme_synthetic_state() {
        let mut a = SessionizeBoundaryState::new();
        a.threshold_us = 0;
        a.update(1);
        a.boundaries = i64::MAX;
        a.update(2);
        assert_eq!(a.boundaries, i64::MAX);
        assert_eq!(a.finalize(), i64::MAX);

        let mut b = SessionizeBoundaryState::new();
        b.threshold_us = 0;
        b.update(3);
        let c = a.combine(&b);
        assert_eq!(c.boundaries, i64::MAX);
        assert_eq!(c.finalize(), i64::MAX);
    }

    #[test]
    fn test_direct_rust_negative_threshold_and_out_of_order_guard() {
        let mut s = SessionizeBoundaryState::new();
        s.threshold_us = -500;
        s.update(100);
        s.update(100); // gap 0, negative threshold clamped to 0 -> not > 0
        assert_eq!(s.finalize(), 1);
        s.update(50); // out-of-order ts < prev does not wrap to u64::MAX
        assert_eq!(s.finalize(), 1);
    }

    #[test]
    fn test_state_size_fits_single_cache_line_and_is_copy() {
        assert_eq!(std::mem::size_of::<SessionizeBoundaryState>(), 48);
        let mut a = SessionizeBoundaryState::new();
        a.threshold_us = 100;
        a.update(10);
        let b = a; // Copy
        assert_eq!(a.first_ts(), b.first_ts());
        assert_eq!(a.last_ts(), b.last_ts());
    }

    #[test]
    fn test_out_of_order_earlier_timestamp_updates_first_threshold() {
        // Direct Rust API regression: feeding a timestamp earlier than
        // `first_ts` must update `first_threshold_us` alongside `first_ts` so
        // combining on the right uses the earliest row's actual threshold.
        let mut right = SessionizeBoundaryState::new();
        right.threshold_us = 1_000;
        right.update(500);
        right.threshold_us = 50;
        right.update(100);
        assert_eq!(right.first_ts(), Some(100));
        assert_eq!(right.first_threshold_us, 50);

        let mut left = SessionizeBoundaryState::new();
        left.threshold_us = 1_000;
        left.update(0); // gap to right.first_ts = 100 > 50 -> new session
        left.combine_in_place(&right);
        assert_eq!(left.finalize(), 2);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    fn make_boundary_state(threshold_us: i64, ts: i64) -> SessionizeBoundaryState {
        let mut s = SessionizeBoundaryState::new();
        s.threshold_us = threshold_us;
        s.update(ts);
        s
    }

    proptest! {
        #[test]
        fn combine_is_associative(
            t1 in 0i64..1_000_000,
            t2 in 1_000_000i64..2_000_000,
            t3 in 2_000_000i64..3_000_000,
            threshold in 1i64..2_000_000,
        ) {
            let s1 = make_boundary_state(threshold, t1);
            let s2 = make_boundary_state(threshold, t2);
            let s3 = make_boundary_state(threshold, t3);

            let ab_c = s1.combine(&s2).combine(&s3);
            let a_bc = s1.combine(&s2.combine(&s3));
            prop_assert_eq!(ab_c.finalize(), a_bc.finalize());
        }

        #[test]
        fn combine_with_empty_is_identity(
            ts in 0i64..1_000_000_000,
            threshold in 1i64..1_000_000_000,
        ) {
            let s = make_boundary_state(threshold, ts);
            let empty = SessionizeBoundaryState::new();

            let se = s.combine(&empty);
            let es = empty.combine(&s);
            prop_assert_eq!(se.finalize(), s.finalize());
            prop_assert_eq!(es.finalize(), s.finalize());
        }

        #[test]
        fn single_event_always_one_session(
            ts in 0i64..i64::MAX / 2,
            threshold in 0i64..i64::MAX / 2,
        ) {
            let s = make_boundary_state(threshold, ts);
            prop_assert_eq!(s.finalize(), 1);
        }

        #[test]
        fn monotonic_sessions(
            gap1 in 0i64..2_000_000,
            gap2 in 0i64..2_000_000,
            threshold in 1i64..1_000_000,
        ) {
            // Adding more events should never decrease session count
            let mut s = SessionizeBoundaryState::new();
            s.threshold_us = threshold;
            s.update(0);
            let sessions_1 = s.finalize();

            s.update(gap1);
            let sessions_2 = s.finalize();

            s.update(gap1 + gap2);
            let sessions_3 = s.finalize();

            prop_assert!(sessions_2 >= sessions_1);
            prop_assert!(sessions_3 >= sessions_2);
        }

        #[test]
        fn combine_monoid_with_null_and_empty_segments(
            kind_a in 0u8..3,
            kind_b in 0u8..3,
            kind_c in 0u8..3,
            d1 in 0i64..500_000,
            d2 in 0i64..500_000,
            threshold in 0i64..400_000,
        ) {
            let make = |kind: u8, ts: i64| {
                let mut s = SessionizeBoundaryState::new();
                match kind {
                    0 => {} // empty identity
                    1 => s.mark_null_row(),
                    _ => {
                        s.threshold_us = threshold;
                        s.update(ts);
                    }
                }
                s
            };
            let a = make(kind_a, 0);
            let b = make(kind_b, d1);
            let c = make(kind_c, d1 + d2);
            let empty = SessionizeBoundaryState::new();

            // Two-sided identity for all segment kinds (empty, null-row, data).
            for s in [&a, &b, &c] {
                let l = empty.combine(s);
                let r = s.combine(&empty);
                prop_assert_eq!(l.first_ts(), s.first_ts());
                prop_assert_eq!(l.last_ts(), s.last_ts());
                prop_assert_eq!(l.boundaries, s.boundaries);
                prop_assert_eq!(l.current_row_null, s.current_row_null);
                prop_assert_eq!(r.first_ts(), s.first_ts());
                prop_assert_eq!(r.last_ts(), s.last_ts());
                prop_assert_eq!(r.boundaries, s.boundaries);
                prop_assert_eq!(r.current_row_null, s.current_row_null);
            }

            // Full associativity including `current_row_null`.
            let ab_c = a.combine(&b).combine(&c);
            let a_bc = a.combine(&b.combine(&c));
            prop_assert_eq!(ab_c.first_ts(), a_bc.first_ts());
            prop_assert_eq!(ab_c.last_ts(), a_bc.last_ts());
            prop_assert_eq!(ab_c.boundaries, a_bc.boundaries);
            prop_assert_eq!(ab_c.current_row_null, a_bc.current_row_null);
            prop_assert_eq!(ab_c.finalize(), a_bc.finalize());
        }
    }
}

#[cfg(test)]
mod infinity_tests {
    use super::*;

    /// `DuckDB` encodes `'infinity'` as `i64::MAX` and `'-infinity'` as `i64::MIN+1`.
    /// Gaps touching them are infinite and must open boundaries, not wrap.
    #[test]
    fn test_boundary_state_infinite_gap_saturates() {
        let mut state = SessionizeBoundaryState::new();
        state.threshold_us = 1_800_000_000;
        state.update(-i64::MAX);
        state.update(1_700_000_000_000_000); // ~2023-11
        state.update(i64::MAX);
        assert_eq!(state.finalize(), 3, "both infinite gaps open sessions");
    }

    #[test]
    fn test_boundary_combine_infinite_cross_gap_saturates() {
        let mut left = SessionizeBoundaryState::new();
        left.threshold_us = 1_800_000_000;
        left.update(-i64::MAX);
        let mut right = SessionizeBoundaryState::new();
        right.threshold_us = 1_800_000_000;
        right.update(i64::MAX);
        let combined = left.combine(&right);
        assert_eq!(
            combined.finalize(),
            2,
            "infinite cross-segment gap is a boundary"
        );
    }

    #[test]
    fn test_nanos_submicrosecond_and_exact_boundaries() {
        // Sub-microsecond gap (399 ns) with 0s threshold opens a new session.
        let mut zero = SessionizeBoundaryState::new();
        zero.timestamp_unit = TimestampUnit::Nanos;
        zero.threshold_us = 0;
        zero.update(1);
        zero.update(400);
        assert_eq!(zero.finalize(), 2);

        // 1 microsecond threshold = exactly 1_000 ns.
        let mut exact = SessionizeBoundaryState::new();
        exact.timestamp_unit = TimestampUnit::Nanos;
        exact.threshold_us = 1;
        exact.update(1);
        exact.update(1_001); // gap == 1_000 ns -> same session
        assert_eq!(exact.finalize(), 1);
        exact.update(2_002); // gap == 1_001 ns -> new session
        assert_eq!(exact.finalize(), 2);
    }

    #[test]
    fn test_nanos_large_intervals_and_combine_propagation() {
        use crate::common::timestamp::MICROS_PER_DAY;

        // 300-year gap threshold (> i64::MAX ns, fits in u64 ns): exact without overflow.
        let mut left = SessionizeBoundaryState::new();
        left.timestamp_unit = TimestampUnit::Nanos;
        left.threshold_us = 109_500 * MICROS_PER_DAY;
        left.update(-8_000_000_000_000_000_000); // ~1716
        let mut right = SessionizeBoundaryState::new();
        right.timestamp_unit = TimestampUnit::Nanos;
        right.threshold_us = 109_500 * MICROS_PER_DAY;
        right.update(7_000_000_000_000_000_000); // ~2191 (gap 15e18 ns > 9.46e18 ns)

        // Combining into a fresh default target preserves TimestampUnit::Nanos.
        let combined = SessionizeBoundaryState::new()
            .combine(&left)
            .combine(&right);
        assert_eq!(combined.timestamp_unit, TimestampUnit::Nanos);
        assert_eq!(combined.finalize(), 2);

        // 1_000_000-day threshold (> u64::MAX ns): saturates cleanly, no new session.
        let mut huge = SessionizeBoundaryState::new();
        huge.timestamp_unit = TimestampUnit::Nanos;
        huge.threshold_us = 1_000_000 * MICROS_PER_DAY;
        huge.update(i64::MIN);
        huge.update(i64::MAX);
        assert_eq!(huge.finalize(), 1);
    }
}
