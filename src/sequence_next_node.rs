// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! `sequence_next_node` — Returns the next event value after a matched sequence.
//!
//! Implements `ClickHouse`'s `sequenceNextNode` function for flow analysis.
//! Given a sequence of event conditions (event1, event2, ..., eventN), finds
//! the sequential match and returns the value of the adjacent event.
//!
//! # SQL Usage
//!
//! ```sql
//! -- What page do users visit after Home → Product?
//! SELECT user_id,
//!   sequence_next_node('forward', 'first_match', event_time, page,
//!     page = 'Home',           -- base_condition
//!     page = 'Home',           -- event1
//!     page = 'Product'         -- event2
//!   ) as next_page
//! FROM events
//! GROUP BY user_id
//! ```
//!
//! # Matching Algorithm
//!
//! Mirrors `ClickHouse`'s `sequenceNextNode` exactly (verified against
//! `AggregateFunctionSequenceNextNode.cpp`):
//!
//! 1. Events are sorted by `(timestamp, value, base_condition, conditions)` —
//!    the value tie-break matches `ClickHouse`'s comparator, and the rest make
//!    the order total, so results are deterministic under parallel combines.
//! 2. A single base (anchor) index is selected per [`Base`]: `head`/`tail`
//!    are the literal first/last events (which must satisfy the base
//!    condition), `first_match`/`last_match` scan for an event satisfying
//!    both the base condition and `event1`.
//! 3. The chain must match **consecutive** events: `eventK` at `base + k`
//!    (forward) or `base - k` (backward). Interleaved non-matching events
//!    break the chain, and a failed chain is NOT retried at other anchors.
//! 4. On a full match the value at `base ± num_steps` is returned; `NULL`
//!    when that index falls off either end.
//!
//! # Value storage
//!
//! Every event keeps its `VARCHAR` value, since any event can be the one
//! returned. Each `StoredEvent` is a 24-byte `Copy` record that stores
//! strings up to 10 UTF-8 bytes directly inline (zero heap allocation, zero
//! second-buffer DRAM miss during `update`, pure `memcpy` during `combine`).
//! Values longer than 10 bytes are appended back to back into one byte buffer
//! (`values`) with adjacent deduplication and `(start, len)` offsets in the
//! record. The first two events live inline in a `SmallVec<[StoredEvent; 2]>`,
//! so 1–2 event groups with short values make zero heap allocations and leak
//! nothing if `DuckDB` stops a grouped scan early (`LIMIT`). Both the event
//! list and the external value buffer grow with `try_reserve`, so memory
//! exhaustion is a reported error, not an abort.

use std::sync::Arc;

/// Direction of traversal for sequence matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Match the chain at ascending positions from the anchor. Returns the
    /// value of the event immediately after the chain.
    Forward,
    /// Match the chain at descending positions from the anchor. Returns the
    /// value of the event immediately before the chain.
    Backward,
}

/// Base position for starting the sequence match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    /// Anchor at the literal first event (chronologically). That event must
    /// itself satisfy `base_condition`, otherwise there is no match.
    Head,
    /// Anchor at the literal last event (chronologically). That event must
    /// itself satisfy `base_condition`, otherwise there is no match.
    Tail,
    /// Anchor at the first event satisfying both `base_condition` and `event1`.
    FirstMatch,
    /// Anchor at the last event satisfying both `base_condition` and `event1`.
    LastMatch,
}

/// A timestamped event with a string value, as one input row.
///
/// [`SequenceNextNodeState::update`] takes this convenient owned form (tests
/// and benchmarks build it); the aggregate itself calls
/// [`SequenceNextNodeState::try_push`] with a borrowed `&str` and allocates
/// nothing per event.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NextNodeEvent {
    /// Timestamp in microseconds since Unix epoch.
    pub timestamp_us: i64,
    /// The event column value (candidate return value); `None` for `NULL`.
    pub value: Option<Arc<str>>,
    /// Whether the base condition is satisfied for this event.
    pub base_condition: bool,
    /// Bitmask of which sequential event conditions this event satisfies.
    /// Bit `i` is set if this event matches event `i+1` (1-indexed) in the chain.
    pub conditions: u32,
}

impl NextNodeEvent {
    /// Creates a new event with the given timestamp, value, base condition, and conditions bitmask.
    #[must_use]
    pub fn new(
        timestamp_us: i64,
        value: Option<Arc<str>>,
        base_condition: bool,
        conditions: u32,
    ) -> Self {
        Self {
            timestamp_us,
            value,
            base_condition,
            conditions,
        }
    }
}

/// Why a state could not store another event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreError {
    /// The allocator could not grow the event list or the value buffer.
    OutOfMemory,
    /// The group's values need more than `u32::MAX` bytes (4 GiB) of buffer.
    TooLarge,
}

/// Maximum byte length stored inline inside [`StoredEvent`] without touching
/// the group's heap value buffer.
///
/// Ten inline bytes pack into the exact 24-byte `StoredEvent` layout alongside
/// `timestamp_us: i64`, `conditions: u32`, `value_tag: u8`, and
/// `base_condition: bool` (zero padding bytes, zero `unsafe`). Strings up to
/// 10 bytes (e.g. `'home'`, `'cart'`, `'checkout'`, `'page12'`, status codes)
/// require no `values` heap allocation, no DRAM fetch from a second buffer
/// during `update`, and no offset rebasing during `combine`.
const INLINE_VALUE_CAP: usize = 10;

/// `value_tag` marking a value stored in `SequenceNextNodeState::values`
/// (bytes `0..4` = `start: u32`, bytes `4..8` = `len: u32`, native-endian).
const EXTERNAL_VALUE_TAG: u8 = 254;

/// `value_tag` marking a SQL `NULL` value.
const NO_VALUE_TAG: u8 = 255;

/// One stored event (24 bytes, `Copy`).
///
/// Its string value is either:
/// - `NULL` (`value_tag == NO_VALUE_TAG`),
/// - inline UTF-8 in `payload[..value_tag as usize]` (`value_tag <= 10`), or
/// - external slice `values[start..start + len]` (`value_tag == EXTERNAL_VALUE_TAG`).
#[derive(Debug, Clone, Copy)]
struct StoredEvent {
    timestamp_us: i64,
    conditions: u32,
    payload: [u8; INLINE_VALUE_CAP],
    value_tag: u8,
    base_condition: bool,
}

impl StoredEvent {
    #[inline]
    const fn new_null(timestamp_us: i64, base_condition: bool, conditions: u32) -> Self {
        Self {
            timestamp_us,
            conditions,
            payload: [0; INLINE_VALUE_CAP],
            value_tag: NO_VALUE_TAG,
            base_condition,
        }
    }

    #[inline]
    fn new_inline(timestamp_us: i64, text: &str, base_condition: bool, conditions: u32) -> Self {
        let bytes = text.as_bytes();
        let mut payload = [0u8; INLINE_VALUE_CAP];
        payload[..bytes.len()].copy_from_slice(bytes);
        // `bytes.len() <= INLINE_VALUE_CAP (10)` always fits in `u8`.
        #[allow(
            clippy::cast_possible_truncation,
            reason = "caller guarantees text.len() <= INLINE_VALUE_CAP (10)"
        )]
        let value_tag = bytes.len() as u8;
        Self {
            timestamp_us,
            conditions,
            payload,
            value_tag,
            base_condition,
        }
    }

    #[inline]
    fn new_external(
        timestamp_us: i64,
        start: u32,
        len: u32,
        base_condition: bool,
        conditions: u32,
    ) -> Self {
        let mut payload = [0u8; INLINE_VALUE_CAP];
        payload[0..4].copy_from_slice(&start.to_ne_bytes());
        payload[4..8].copy_from_slice(&len.to_ne_bytes());
        Self {
            timestamp_us,
            conditions,
            payload,
            value_tag: EXTERNAL_VALUE_TAG,
            base_condition,
        }
    }

    #[inline]
    const fn is_external(self) -> bool {
        self.value_tag == EXTERNAL_VALUE_TAG
    }

    #[inline]
    const fn external_span(self) -> (u32, u32) {
        let p = self.payload;
        let start = u32::from_ne_bytes([p[0], p[1], p[2], p[3]]);
        let len = u32::from_ne_bytes([p[4], p[5], p[6], p[7]]);
        (start, len)
    }

    #[inline]
    fn with_shifted_start(mut self, shift: u32) -> Self {
        if self.is_external() {
            let (start, _) = self.external_span();
            self.payload[0..4].copy_from_slice(&(start + shift).to_ne_bytes());
        }
        self
    }

    #[inline]
    fn value_bytes<'a>(&'a self, values: &'a str) -> Option<&'a [u8]> {
        match self.value_tag {
            NO_VALUE_TAG => None,
            EXTERNAL_VALUE_TAG => {
                let (start, len) = self.external_span();
                Some(&values.as_bytes()[start as usize..][..len as usize])
            }
            inline_len => Some(&self.payload[..usize::from(inline_len)]),
        }
    }
}

/// State for the `sequence_next_node` aggregate function.
///
/// Collects events with string values during `update`, then performs
/// sequential matching during `finalize` to find the next event value
/// after a completed sequence match.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SequenceNextNodeState {
    /// Collected events, queried in O(N) by `(timestamp, value, base_condition,
    /// conditions)` in finalize. The first two live inline so tiny 1–2 event
    /// groups (and short `<= 10 B` values) make zero heap allocations and leak
    /// nothing on `LIMIT`.
    events: smallvec::SmallVec<[StoredEvent; 2]>,
    /// The events' values, back to back (valid UTF-8, see the module docs).
    values: String,
    /// Direction of traversal (forward or backward).
    pub direction: Option<Direction>,
    /// Base position for matching.
    pub base: Option<Base>,
    /// Whether at least one stored event satisfies both `base_condition` and
    /// `event1` (bit 0). Packs into the trailing padding of
    /// `SequenceNextNodeState` (0 extra bytes; `FfiState` stays 104 B) and lets
    /// `finalize_str` return `None` in O(1) across all `(Direction, Base)`
    /// modes when no candidate anchor exists.
    has_anchor: bool,
    /// Number of event condition steps in the sequence.
    pub num_steps: usize,
}

impl SequenceNextNodeState {
    /// Creates a new empty state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            events: smallvec::SmallVec::new_const(),
            values: String::new(),
            direction: None,
            base: None,
            has_anchor: false,
            num_steps: 0,
        }
    }

    /// Number of collected events.
    #[must_use]
    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    /// Whether no event has been collected.
    #[must_use]
    pub fn has_no_events(&self) -> bool {
        self.events.is_empty()
    }

    /// Sets the direction parameter.
    pub fn set_direction(&mut self, direction: Direction) {
        if self.direction.is_none() {
            self.direction = Some(direction);
        }
    }

    /// Sets the base parameter.
    pub fn set_base(&mut self, base: Base) {
        if self.base.is_none() {
            self.base = Some(base);
        }
    }

    /// Parses a direction string.
    ///
    /// Returns `None` for unrecognized direction strings.
    #[must_use]
    pub fn parse_direction(s: &str) -> Option<Direction> {
        match s.trim() {
            s if s.eq_ignore_ascii_case("forward") => Some(Direction::Forward),
            s if s.eq_ignore_ascii_case("backward") => Some(Direction::Backward),
            _ => None,
        }
    }

    /// Parses a base string.
    ///
    /// Returns `None` for unrecognized base strings.
    #[must_use]
    pub fn parse_base(s: &str) -> Option<Base> {
        match s.trim() {
            s if s.eq_ignore_ascii_case("head") => Some(Base::Head),
            s if s.eq_ignore_ascii_case("tail") => Some(Base::Tail),
            s if s.eq_ignore_ascii_case("first_match") => Some(Base::FirstMatch),
            s if s.eq_ignore_ascii_case("last_match") => Some(Base::LastMatch),
            _ => None,
        }
    }

    /// Pre-reserves capacity for `additional` events, returning
    /// [`StoreError::OutOfMemory`] instead of aborting on allocation failure.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::OutOfMemory`] if the event buffer cannot grow.
    pub fn try_reserve_events(&mut self, additional: usize) -> Result<(), StoreError> {
        self.events
            .try_reserve(additional)
            .map_err(|_| StoreError::OutOfMemory)
    }

    /// Pre-reserves capacity for `additional` value bytes, returning
    /// [`StoreError::OutOfMemory`] instead of aborting on allocation failure.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::OutOfMemory`] if the value buffer cannot grow.
    pub fn try_reserve_values(&mut self, additional: usize) -> Result<(), StoreError> {
        if self.values.capacity() - self.values.len() < additional {
            self.values
                .try_reserve(additional)
                .map_err(|_| StoreError::OutOfMemory)?;
        }
        Ok(())
    }

    /// The string of `event`'s value, or `None` for a `NULL` value.
    #[inline]
    fn value_of<'a>(&'a self, event: &'a StoredEvent) -> Option<&'a str> {
        match event.value_tag {
            NO_VALUE_TAG => None,
            EXTERNAL_VALUE_TAG => {
                let (start, len) = event.external_span();
                Some(&self.values[start as usize..][..len as usize])
            }
            inline_len => {
                let bytes = &event.payload[..usize::from(inline_len)];
                Some(std::str::from_utf8(bytes).expect("inline bytes were copied from valid &str"))
            }
        }
    }

    /// Cold allocation path for growing `self.events` by at least 1 slot.
    ///
    /// Jumps straight to 16 slots (384 B) on the first heap spill from inline
    /// storage to skip `2 -> 4 -> 8 -> 16` realloc churn across parallel
    /// partial states, falling back to `+1` under extreme memory pressure.
    #[cold]
    #[inline(never)]
    fn reserve_one_event(&mut self) -> Result<(), StoreError> {
        let want = if self.events.spilled() {
            1
        } else {
            16usize.saturating_sub(self.events.len()).max(1)
        };
        if self.events.try_reserve(want).is_err()
            && (want == 1 || self.events.try_reserve(1).is_err())
        {
            return Err(StoreError::OutOfMemory);
        }
        Ok(())
    }

    /// Cold allocation path for growing `self.values` to fit `len` bytes.
    ///
    /// On the first non-empty string, reserves at least 32 bytes (matching
    /// allocator minimum slab sizes) to skip 8 -> 16 -> 32 early realloc churn,
    /// falling back to the exact length under extreme memory pressure.
    #[cold]
    #[inline(never)]
    fn reserve_value_bytes(&mut self, len: usize) -> Result<(), StoreError> {
        let want = if self.values.is_empty() {
            len.max(32)
        } else {
            len
        };
        if self.values.try_reserve(want).is_err()
            && (want == len || self.values.try_reserve(len).is_err())
        {
            return Err(StoreError::OutOfMemory);
        }
        Ok(())
    }

    /// Shared event-push body assuming `self.events` already has room for 1
    /// more [`StoredEvent`].
    #[inline]
    fn push_event_inner(
        &mut self,
        timestamp_us: i64,
        value: Option<&str>,
        base_condition: bool,
        conditions: u32,
    ) -> Result<(), StoreError> {
        let event = match value {
            None => StoredEvent::new_null(timestamp_us, base_condition, conditions),
            Some(text) if text.len() <= INLINE_VALUE_CAP => {
                StoredEvent::new_inline(timestamp_us, text, base_condition, conditions)
            }
            Some(text) => {
                let (start, len) = match self.events.last() {
                    // Repeated long values are common (a URL or status that
                    // holds): share the previous event's bytes.
                    Some(previous)
                        if previous.is_external()
                            && previous.value_bytes(&self.values) == Some(text.as_bytes()) =>
                    {
                        previous.external_span()
                    }
                    _ => {
                        let len = u32::try_from(text.len()).map_err(|_| StoreError::TooLarge)?;
                        let start =
                            u32::try_from(self.values.len()).map_err(|_| StoreError::TooLarge)?;
                        if start.checked_add(len).is_none() {
                            return Err(StoreError::TooLarge);
                        }
                        if self.values.capacity() - self.values.len() < text.len() {
                            self.reserve_value_bytes(text.len())?;
                        }
                        self.values.push_str(text);
                        (start, len)
                    }
                };
                StoredEvent::new_external(timestamp_us, start, len, base_condition, conditions)
            }
        };
        self.events.push(event);
        if base_condition && (conditions & 1 != 0) {
            self.has_anchor = true;
        }
        Ok(())
    }

    /// Adds an event to the state.
    ///
    /// All events are stored regardless of conditions because any event could
    /// be the "next node" whose value is returned. A value equal to the
    /// previous event's is stored once.
    ///
    /// # Errors
    ///
    /// [`StoreError`] if the event list or the value buffer cannot grow.
    #[inline]
    pub fn try_push(
        &mut self,
        timestamp_us: i64,
        value: Option<&str>,
        base_condition: bool,
        conditions: u32,
    ) -> Result<(), StoreError> {
        if self.events.len() == self.events.capacity() {
            self.reserve_one_event()?;
        }
        self.push_event_inner(timestamp_us, value, base_condition, conditions)
    }

    /// Adds an event to the state when the caller has already pre-reserved
    /// event capacity (e.g. via [`try_reserve_events`](Self::try_reserve_events)
    /// for a whole run), keeping the out-of-line growth path cold while still
    /// falling back safely if capacity is exhausted.
    ///
    /// # Errors
    ///
    /// [`StoreError`] if the event list or the value buffer cannot grow.
    #[inline]
    pub fn try_push_reserved(
        &mut self,
        timestamp_us: i64,
        value: Option<&str>,
        base_condition: bool,
        conditions: u32,
    ) -> Result<(), StoreError> {
        self.try_push(timestamp_us, value, base_condition, conditions)
    }

    /// Adds an event given as a [`NextNodeEvent`].
    ///
    /// # Panics
    ///
    /// If the state cannot grow; the aggregate uses [`try_push`](Self::try_push)
    /// and reports that as a SQL error instead.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "taking owned NextNodeEvent is the established public convenience API"
    )]
    pub fn update(&mut self, event: NextNodeEvent) {
        self.try_push(
            event.timestamp_us,
            event.value.as_deref(),
            event.base_condition,
            event.conditions,
        )
        .expect("sequence_next_node state could not grow");
    }

    /// Combines two states by concatenating their event lists, returning a new state.
    ///
    /// # Panics
    ///
    /// If the combined state cannot grow (see [`update`](Self::update)).
    #[must_use]
    pub fn combine(&self, other: &Self) -> Self {
        let mut combined = self.clone();
        combined.combine_in_place(other);
        combined
    }

    /// Combines another state into `self` in-place by appending its events.
    ///
    /// Preferred for sequential (left-fold) chains. Uses Vec's doubling growth
    /// strategy for O(N) amortized total copies.
    ///
    /// # Panics
    ///
    /// If `self` cannot grow; the aggregate uses
    /// [`try_combine_in_place`](Self::try_combine_in_place).
    pub fn combine_in_place(&mut self, other: &Self) {
        self.try_combine_in_place(other)
            .expect("sequence_next_node state could not grow");
    }

    /// Like [`combine_in_place`](Self::combine_in_place), but reports a
    /// failure to grow instead of panicking. `self` is unchanged on error
    /// (its configuration is propagated only once the events are stored).
    ///
    /// # Errors
    ///
    /// [`StoreError`] if the event list or the value buffer cannot grow.
    pub fn try_combine_in_place(&mut self, other: &Self) -> Result<(), StoreError> {
        if !other.events.is_empty() {
            if other.values.is_empty() {
                // Fast path: all values in `other` are inline or NULL — pure
                // memcpy with zero value-buffer copy or offset rebasing.
                self.events
                    .try_reserve(other.events.len())
                    .map_err(|_| StoreError::OutOfMemory)?;
                self.events.extend_from_slice(&other.events);
            } else {
                // `other`'s values are appended after `self`'s, so its external
                // events' ranges move by the buffer length `self` has now.
                let shift = u32::try_from(self.values.len()).map_err(|_| StoreError::TooLarge)?;
                // The combined buffer must stay addressable by a `u32` offset.
                u32::try_from(other.values.len())
                    .ok()
                    .and_then(|extra| shift.checked_add(extra))
                    .ok_or(StoreError::TooLarge)?;
                self.events
                    .try_reserve(other.events.len())
                    .map_err(|_| StoreError::OutOfMemory)?;
                self.values
                    .try_reserve(other.values.len())
                    .map_err(|_| StoreError::OutOfMemory)?;
                self.values.push_str(&other.values);
                self.events
                    .extend(other.events.iter().map(|&ev| ev.with_shifted_start(shift)));
            }
        }
        self.has_anchor |= other.has_anchor;
        if self.direction.is_none() {
            self.direction = other.direction;
        }
        if self.base.is_none() {
            self.base = other.base;
        }
        if self.num_steps == 0 {
            self.num_steps = other.num_steps;
        }
        Ok(())
    }

    /// Executes the sequence matching and returns the next node's value as a
    /// zero-copy borrow into the state's value buffer.
    ///
    /// Mirrors `ClickHouse`'s `sequenceNextNode` exactly: a single base
    /// (anchor) index is selected per [`Base`], the event chain must match at
    /// **consecutive** sorted positions starting at the anchor (`eventK` at
    /// `base ± k`), and the returned value is the node immediately after
    /// (forward) / before (backward) the chain. If the anchor's chain does not
    /// match, the result is `None` — there is no retry at other anchors.
    ///
    /// Uses O(N) anchor and top-K selection under the total order
    /// `(timestamp, value, base_condition, conditions)` instead of a full
    /// O(N log N) sort, with a read-only zero-swap fast path for `num_steps <= 4`.
    ///
    /// Returns `None` if no match is found or no adjacent event exists.
    pub fn finalize_str(&mut self) -> Option<&str> {
        let k = self.num_steps;
        let n = self.events.len();
        if !self.has_anchor || k == 0 || k > crate::common::event::MAX_EVENT_CONDITIONS || n <= k {
            return None;
        }

        let direction = self.direction.unwrap_or(Direction::Forward);
        let base = self.base.unwrap_or(Base::FirstMatch);
        if matches!(
            (direction, base),
            (Direction::Forward, Base::Tail) | (Direction::Backward, Base::Head)
        ) {
            return None;
        }

        let anchor_idx = self.find_anchor_index(base)?;
        let anchor = self.events[anchor_idx];
        // The anchor itself must satisfy both `base_condition` and step 0
        // (`event1`). For `FirstMatch`/`LastMatch` this already holds; for
        // `Head`/`Tail` checking here rejects non-matching groups in one O(N)
        // read-only pass with zero swaps.
        if !anchor.base_condition || (anchor.conditions & 1 == 0) {
            return None;
        }

        if k <= 4 {
            let next_idx = self.select_small_chain(anchor_idx, direction, base, k)?;
            return self.value_of(&self.events[next_idx]);
        }

        let next_idx = self.select_large_chain(anchor_idx, direction, base, k)?;
        self.value_of(&self.events[next_idx])
    }

    /// Executes the sequence matching and returns the next node's value as an
    /// owned `String`. Prefer [`finalize_str`](Self::finalize_str) when a
    /// borrowed `&str` suffices.
    pub fn finalize(&mut self) -> Option<String> {
        self.finalize_str().map(str::to_owned)
    }

    /// Total ordering on stored events: `(timestamp, value, base_condition, conditions)`.
    ///
    /// `ClickHouse` stable-sorts by `(timestamp, value)` and leaves events
    /// equal on both in arrival order, so its result can change with row
    /// order and thread count. Breaking those ties by the conditions makes
    /// the order total, so the result never depends on arrival order. `None`
    /// values order before all strings, and strings by their bytes (which is
    /// `str` order).
    #[inline]
    fn cmp_events(a: &StoredEvent, b: &StoredEvent, values: &str) -> std::cmp::Ordering {
        a.timestamp_us.cmp(&b.timestamp_us).then_with(|| {
            let val_ord =
                if a.is_external() && b.is_external() && a.payload[0..8] == b.payload[0..8] {
                    std::cmp::Ordering::Equal
                } else {
                    a.value_bytes(values).cmp(&b.value_bytes(values))
                };
            val_ord
                .then_with(|| a.base_condition.cmp(&b.base_condition))
                .then_with(|| a.conditions.cmp(&b.conditions))
        })
    }

    /// Finds the anchor index in one read-only O(N) scan under [`Self::cmp_events`].
    fn find_anchor_index(&self, base: Base) -> Option<usize> {
        let events = &self.events;
        let values = &self.values;
        match base {
            Base::Head => {
                let mut best = 0usize;
                for (i, ev) in events.iter().enumerate().skip(1) {
                    let cur = &events[best];
                    if ev.timestamp_us < cur.timestamp_us
                        || (ev.timestamp_us == cur.timestamp_us
                            && Self::cmp_events(ev, cur, values).is_lt())
                    {
                        best = i;
                    }
                }
                Some(best)
            }
            Base::Tail => {
                let mut best = 0usize;
                for (i, ev) in events.iter().enumerate().skip(1) {
                    let cur = &events[best];
                    if ev.timestamp_us > cur.timestamp_us
                        || (ev.timestamp_us == cur.timestamp_us
                            && Self::cmp_events(ev, cur, values).is_gt())
                    {
                        best = i;
                    }
                }
                Some(best)
            }
            Base::FirstMatch => {
                let mut best: Option<usize> = None;
                for (i, ev) in events.iter().enumerate() {
                    if !ev.base_condition || (ev.conditions & 1 == 0) {
                        continue;
                    }
                    match best {
                        None => best = Some(i),
                        Some(b) => {
                            let cur = &events[b];
                            if ev.timestamp_us < cur.timestamp_us
                                || (ev.timestamp_us == cur.timestamp_us
                                    && Self::cmp_events(ev, cur, values).is_lt())
                            {
                                best = Some(i);
                            }
                        }
                    }
                }
                best
            }
            Base::LastMatch => {
                let mut best: Option<usize> = None;
                for (i, ev) in events.iter().enumerate() {
                    if !ev.base_condition || (ev.conditions & 1 == 0) {
                        continue;
                    }
                    match best {
                        None => best = Some(i),
                        Some(b) => {
                            let cur = &events[b];
                            if ev.timestamp_us > cur.timestamp_us
                                || (ev.timestamp_us == cur.timestamp_us
                                    && Self::cmp_events(ev, cur, values).is_gt())
                            {
                                best = Some(i);
                            }
                        }
                    }
                }
                best
            }
        }
    }

    /// Whether `ev` (at `i != anchor_idx`) lies on the target side of `anchor`
    /// in sorted order, accounting for exact tie placement (`FirstMatch` picks
    /// the first copy of a tied anchor; `LastMatch` picks the last copy).
    #[inline]
    fn is_on_target_side(
        ev: &StoredEvent,
        anchor: &StoredEvent,
        values: &str,
        direction: Direction,
        base: Base,
    ) -> bool {
        match (direction, base) {
            (Direction::Forward, Base::Head) | (Direction::Backward, Base::Tail) => true,
            (Direction::Forward, Base::FirstMatch) => {
                ev.timestamp_us > anchor.timestamp_us
                    || (ev.timestamp_us == anchor.timestamp_us
                        && Self::cmp_events(ev, anchor, values).is_ge())
            }
            (Direction::Forward, Base::LastMatch) => {
                ev.timestamp_us > anchor.timestamp_us
                    || (ev.timestamp_us == anchor.timestamp_us
                        && Self::cmp_events(ev, anchor, values).is_gt())
            }
            (Direction::Backward, Base::LastMatch) => {
                ev.timestamp_us < anchor.timestamp_us
                    || (ev.timestamp_us == anchor.timestamp_us
                        && Self::cmp_events(ev, anchor, values).is_le())
            }
            (Direction::Backward, Base::FirstMatch) => {
                ev.timestamp_us < anchor.timestamp_us
                    || (ev.timestamp_us == anchor.timestamp_us
                        && Self::cmp_events(ev, anchor, values).is_lt())
            }
            _ => false,
        }
    }

    /// Read-only O(N) top-K selection for `k <= 4` (`best` fits in registers /
    /// L1 stack, performing zero writes to `self.events`).
    fn select_small_chain(
        &self,
        anchor_idx: usize,
        direction: Direction,
        base: Base,
        k: usize,
    ) -> Option<usize> {
        let events = &self.events;
        let values = &self.values;
        let anchor = events[anchor_idx];
        let mut best = [0usize; 4];
        let mut found = 0usize;

        match direction {
            Direction::Forward => {
                for (i, ev) in events.iter().enumerate() {
                    if i == anchor_idx
                        || !Self::is_on_target_side(ev, &anchor, values, direction, base)
                    {
                        continue;
                    }
                    if found == k {
                        let worst = &events[best[k - 1]];
                        if ev.timestamp_us > worst.timestamp_us
                            || (ev.timestamp_us == worst.timestamp_us
                                && !Self::cmp_events(ev, worst, values).is_lt())
                        {
                            continue;
                        }
                    }
                    let mut pos = if found < k {
                        let p = found;
                        found += 1;
                        p
                    } else {
                        k - 1
                    };
                    while pos > 0 && Self::cmp_events(ev, &events[best[pos - 1]], values).is_lt() {
                        best[pos] = best[pos - 1];
                        pos -= 1;
                    }
                    best[pos] = i;
                }
            }
            Direction::Backward => {
                for (i, ev) in events.iter().enumerate() {
                    if i == anchor_idx
                        || !Self::is_on_target_side(ev, &anchor, values, direction, base)
                    {
                        continue;
                    }
                    if found == k {
                        let worst = &events[best[k - 1]];
                        if ev.timestamp_us < worst.timestamp_us
                            || (ev.timestamp_us == worst.timestamp_us
                                && !Self::cmp_events(ev, worst, values).is_gt())
                        {
                            continue;
                        }
                    }
                    let mut pos = if found < k {
                        let p = found;
                        found += 1;
                        p
                    } else {
                        k - 1
                    };
                    while pos > 0 && Self::cmp_events(ev, &events[best[pos - 1]], values).is_gt() {
                        best[pos] = best[pos - 1];
                        pos -= 1;
                    }
                    best[pos] = i;
                }
            }
        }

        if found < k {
            return None;
        }
        for step in 1..k {
            if (events[best[step - 1]].conditions >> step) & 1 == 0 {
                return None;
            }
        }
        Some(best[k - 1])
    }

    /// General O(N) partition + `select_nth_unstable_by` path for `k > 4`.
    fn select_large_chain(
        &mut self,
        anchor_idx: usize,
        direction: Direction,
        base: Base,
        k: usize,
    ) -> Option<usize> {
        let n = self.events.len();
        self.events.swap(0, anchor_idx);
        let anchor = self.events[0];
        let values = &self.values;

        let mut write = 1usize;
        for read in 1..n {
            if Self::is_on_target_side(&self.events[read], &anchor, values, direction, base) {
                if write != read {
                    self.events.swap(write, read);
                }
                write += 1;
            }
        }
        let m = write - 1;
        if m < k {
            return None;
        }

        let candidates = &mut self.events[1..=m];
        match direction {
            Direction::Forward => {
                if m > k {
                    candidates.select_nth_unstable_by(k - 1, |a, b| Self::cmp_events(a, b, values));
                }
                candidates[..k].sort_unstable_by(|a, b| Self::cmp_events(a, b, values));
                for step in 1..k {
                    if (candidates[step - 1].conditions >> step) & 1 == 0 {
                        return None;
                    }
                }
                Some(k)
            }
            Direction::Backward => {
                let split = m - k;
                if split > 0 {
                    candidates.select_nth_unstable_by(split, |a, b| Self::cmp_events(a, b, values));
                }
                candidates[split..].sort_unstable_by(|a, b| Self::cmp_events(a, b, values));
                for step in 1..k {
                    if (candidates[m - step].conditions >> step) & 1 == 0 {
                        return None;
                    }
                }
                Some(1 + split)
            }
        }
    }
    /// Sorts events in-place by [`Self::cmp_events`] (test-only oracle helper).
    #[cfg(test)]
    fn sort_events(&mut self) {
        let Self { events, values, .. } = self;
        events.sort_unstable_by(|a, b| Self::cmp_events(a, b, values));
    }

    /// Reference full-sort implementation of [`Self::finalize_str`] used to
    /// verify the O(N) selection paths across all `(Direction, Base)` pairs.
    #[cfg(test)]
    fn finalize_str_reference_sort(&mut self) -> Option<&str> {
        let max_cond = crate::common::event::MAX_EVENT_CONDITIONS;
        if self.events.is_empty() || self.num_steps == 0 || self.num_steps > max_cond {
            return None;
        }
        self.sort_events();
        let direction = self.direction.unwrap_or(Direction::Forward);
        let base = self.base.unwrap_or(Base::FirstMatch);
        let n = self.events.len();
        let base_idx = match base {
            Base::Head => self.events[0].base_condition.then_some(0),
            Base::Tail => self.events[n - 1].base_condition.then_some(n - 1),
            Base::FirstMatch => (0..n)
                .find(|&i| self.events[i].base_condition && self.events[i].conditions & 1 != 0),
            Base::LastMatch => (0..n)
                .rev()
                .find(|&i| self.events[i].base_condition && self.events[i].conditions & 1 != 0),
        }?;
        match direction {
            Direction::Forward => {
                for step in 0..self.num_steps {
                    let pos = base_idx + step;
                    if pos >= n || (self.events[pos].conditions >> step) & 1 == 0 {
                        return None;
                    }
                }
                let next = base_idx + self.num_steps;
                (next < n)
                    .then(|| self.value_of(&self.events[next]))
                    .flatten()
            }
            Direction::Backward => {
                for step in 0..self.num_steps {
                    if step > base_idx {
                        return None;
                    }
                    let pos = base_idx - step;
                    if (self.events[pos].conditions >> step) & 1 == 0 {
                        return None;
                    }
                }
                (base_idx >= self.num_steps)
                    .then(|| self.value_of(&self.events[base_idx - self.num_steps]))
                    .flatten()
            }
        }
    }
}

impl Default for SequenceNextNodeState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ties_on_timestamp_and_value_do_not_depend_on_arrival_order() {
        // Events tying on (timestamp, value) but differing in whether they
        // match event1. ClickHouse keeps such ties in arrival order (its
        // result for these rows is 'a' or NULL depending on row order), and
        // the old (timestamp, value) key did the same. The total sort key
        // orders the event1 match after the non-match whatever the arrival
        // order, so the head anchor never satisfies event1: NULL both ways.
        let run = |first_matches: bool| {
            let mut state = SequenceNextNodeState::new();
            state.set_direction(Direction::Forward);
            state.set_base(Base::Head);
            state.num_steps = 1;
            state.update(make_event(0, "a", true, &[first_matches]));
            state.update(make_event(0, "a", true, &[!first_matches]));
            state.update(make_event(1_000_000, "z", true, &[false]));
            state.finalize()
        };
        assert_eq!(run(true), None);
        assert_eq!(run(false), None);
    }

    #[test]
    fn num_steps_beyond_32_does_not_shift_overflow() {
        // CORR-8: direct Rust callers setting `num_steps > 32` must return
        // `None` instead of overflowing `u32 >> step`.
        for direction in [Direction::Forward, Direction::Backward] {
            let mut state = SequenceNextNodeState::new();
            state.direction = Some(direction);
            state.base = Some(match direction {
                Direction::Forward => Base::Head,
                Direction::Backward => Base::Tail,
            });
            state.num_steps = 33;
            for i in 0..35_i64 {
                state.update(NextNodeEvent::new(
                    i * 1_000_000,
                    Some(Arc::from("v")),
                    true,
                    u32::MAX,
                ));
            }
            assert_eq!(state.finalize(), None);
        }
    }

    fn make_event(ts: i64, value: &str, base_cond: bool, conds: &[bool]) -> NextNodeEvent {
        let mut bitmask: u32 = 0;
        for (i, &c) in conds.iter().enumerate() {
            if c {
                bitmask |= 1 << i;
            }
        }
        NextNodeEvent {
            timestamp_us: ts,
            value: Some(Arc::from(value)),
            base_condition: base_cond,
            conditions: bitmask,
        }
    }

    fn make_null_event(ts: i64, base_cond: bool, conds: &[bool]) -> NextNodeEvent {
        let mut bitmask: u32 = 0;
        for (i, &c) in conds.iter().enumerate() {
            if c {
                bitmask |= 1 << i;
            }
        }
        NextNodeEvent {
            timestamp_us: ts,
            value: None,
            base_condition: base_cond,
            conditions: bitmask,
        }
    }

    // --- Value buffer ---

    fn forward_head_state() -> SequenceNextNodeState {
        let mut state = SequenceNextNodeState::new();
        state.set_direction(Direction::Forward);
        state.set_base(Base::Head);
        state.num_steps = 1;
        state
    }

    #[test]
    fn empty_string_value_is_distinct_from_null() {
        let mut empty = forward_head_state();
        empty.update(make_event(1, "A", true, &[true]));
        empty.update(make_event(2, "", false, &[false]));
        assert_eq!(empty.finalize(), Some(String::new()));

        let mut null = forward_head_state();
        null.update(make_event(1, "A", true, &[true]));
        null.update(make_null_event(2, false, &[false]));
        assert_eq!(null.finalize(), None);
    }

    #[test]
    fn repeated_adjacent_values_are_stored_once() {
        // Short values (<= 10 bytes) stay completely inline with zero heap buffer.
        let mut short_state = forward_head_state();
        for ts in 1..=4 {
            short_state.update(make_event(ts, "page", false, &[false]));
        }
        assert_eq!(short_state.event_count(), 4);
        assert_eq!(short_state.values.len(), 0);

        // Long values (> 10 bytes) spill into `values` with adjacent deduplication.
        let mut state = forward_head_state();
        let long_a = "https://example.com/a";
        let long_b = "https://example.com/b";
        for ts in 1..=4 {
            state.update(make_event(ts, long_a, false, &[false]));
        }
        state.update(make_event(5, long_b, false, &[false]));
        state.update(make_event(6, long_a, false, &[false]));
        assert_eq!(state.event_count(), 6);
        // long_a + long_b + long_a again (not adjacent to the first run).
        assert_eq!(
            state.values.len(),
            long_a.len() + long_b.len() + long_a.len()
        );
    }

    #[test]
    fn combine_moves_the_value_ranges_of_the_appended_events() {
        // Interleaved timestamps, so the sorted order mixes both states' values.
        let mut a = forward_head_state();
        a.update(make_event(1, "head", true, &[true]));
        a.update(make_event(3, "third", false, &[false]));
        let mut b = SequenceNextNodeState::new();
        b.update(make_event(2, "second", false, &[false]));
        b.update(make_null_event(4, false, &[false]));
        b.update(make_event(5, "fifth", false, &[false]));

        let mut combined = a.clone();
        combined.combine_in_place(&b);
        assert_eq!(combined.finalize(), Some("second".to_string()));

        // The same events fed to one state give the same chain of values.
        let mut whole = forward_head_state();
        for (ts, value) in [
            (1, Some("head")),
            (3, Some("third")),
            (2, Some("second")),
            (4, None),
            (5, Some("fifth")),
        ] {
            match value {
                Some(v) => whole.update(make_event(ts, v, ts == 1, &[ts == 1])),
                None => whole.update(make_null_event(ts, false, &[false])),
            }
        }
        whole.sort_events();
        let in_order: Vec<Option<&str>> = whole.events.iter().map(|e| whole.value_of(e)).collect();
        let mut combined_sorted = combined.clone();
        combined_sorted.sort_events();
        let combined_order: Vec<Option<&str>> = combined_sorted
            .events
            .iter()
            .map(|e| combined_sorted.value_of(e))
            .collect();
        assert_eq!(in_order, combined_order);
    }

    #[test]
    fn combine_leaves_the_source_unchanged() {
        let mut a = forward_head_state();
        a.update(make_event(1, "x", true, &[true]));
        let mut b = SequenceNextNodeState::new();
        b.update(make_event(2, "y", false, &[false]));
        let before = (b.event_count(), b.values.clone());
        a.combine_in_place(&b);
        assert_eq!((b.event_count(), b.values.clone()), before);
        assert_eq!(a.event_count(), 2);
    }

    #[test]
    fn inline_10b_boundary_and_mixed_combine_sort_order() {
        let mut a = forward_head_state();
        let exact_10 = "0123456789"; // 10 B -> inline
        let spill_11 = "0123456789A"; // 11 B -> external `values`
        let utf8_10 = "ééééé"; // 5 chars = 10 B -> inline
        let utf8_12 = "éééééé"; // 6 chars = 12 B -> external `values`

        a.update(make_event(10, exact_10, true, &[true]));
        a.update(make_event(10, utf8_10, false, &[false]));
        assert_eq!(
            a.values.len(),
            0,
            "values <= 10 B must stay inline with empty heap buffer"
        );
        assert!(
            !a.events.spilled(),
            "<= 2 events must stay inline in SmallVec"
        );

        let mut b = SequenceNextNodeState::new();
        b.update(make_event(10, spill_11, false, &[false]));
        b.update(make_null_event(10, false, &[false]));
        b.update(make_event(10, utf8_12, false, &[false]));
        assert_eq!(b.values.len(), spill_11.len() + utf8_12.len());

        a.combine_in_place(&b);
        a.sort_events();
        let ordered: Vec<Option<&str>> = a.events.iter().map(|e| a.value_of(e)).collect();
        assert_eq!(
            ordered,
            vec![
                None,
                Some(exact_10),
                Some(spill_11),
                Some(utf8_10),
                Some(utf8_12),
            ]
        );

        // Combine two states that BOTH hold `> 10 B` external values (`shift > 0`)
        // plus inline values and timestamp ties between distinct external strings.
        let mut ext_left = forward_head_state();
        let long_beta = "https://example.com/beta";
        let long_alpha = "https://example.com/alpha";
        let long_gamma = "https://example.com/gamma";
        ext_left.update(make_event(10, long_beta, true, &[true]));
        ext_left.update(make_event(20, "short_ok", false, &[false]));

        let mut ext_right = SequenceNextNodeState::new();
        ext_right.update(make_event(10, long_alpha, false, &[false]));
        ext_right.update(make_event(30, long_gamma, false, &[false]));
        ext_right.update(make_event(40, "tiny", false, &[false]));

        ext_left.combine_in_place(&ext_right);
        ext_left.sort_events();
        let ext_ordered: Vec<Option<&str>> = ext_left
            .events
            .iter()
            .map(|e| ext_left.value_of(e))
            .collect();
        assert_eq!(
            ext_ordered,
            vec![
                Some(long_alpha),
                Some(long_beta),
                Some("short_ok"),
                Some(long_gamma),
                Some("tiny"),
            ]
        );
        assert!(!ext_left.has_no_events());
        assert!(SequenceNextNodeState::new().has_no_events());
    }

    #[test]
    fn try_push_reserved_and_state_layout() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<SequenceNextNodeState>(), 96);

        let mut state = forward_head_state();
        state.try_reserve_events(3).unwrap();
        state.try_reserve_values(16).unwrap();
        state.try_push_reserved(30, Some("c"), false, 0).unwrap();
        state.try_push_reserved(10, Some("a"), true, 0b1).unwrap();
        state.try_push_reserved(20, Some("b"), false, 0).unwrap();
        assert_eq!(state.finalize_str(), Some("b"));
    }

    // --- Direction and Base parsing ---

    #[test]
    fn test_parse_direction() {
        assert_eq!(
            SequenceNextNodeState::parse_direction("forward"),
            Some(Direction::Forward)
        );
        assert_eq!(
            SequenceNextNodeState::parse_direction("backward"),
            Some(Direction::Backward)
        );
        assert_eq!(
            SequenceNextNodeState::parse_direction("FORWARD"),
            Some(Direction::Forward)
        );
        assert_eq!(
            SequenceNextNodeState::parse_direction(" backward "),
            Some(Direction::Backward)
        );
        assert_eq!(SequenceNextNodeState::parse_direction("invalid"), None);
        assert_eq!(SequenceNextNodeState::parse_direction(""), None);
    }

    #[test]
    fn test_parse_base() {
        assert_eq!(SequenceNextNodeState::parse_base("head"), Some(Base::Head));
        assert_eq!(SequenceNextNodeState::parse_base("tail"), Some(Base::Tail));
        assert_eq!(
            SequenceNextNodeState::parse_base("first_match"),
            Some(Base::FirstMatch)
        );
        assert_eq!(
            SequenceNextNodeState::parse_base("last_match"),
            Some(Base::LastMatch)
        );
        assert_eq!(SequenceNextNodeState::parse_base("HEAD"), Some(Base::Head));
        assert_eq!(
            SequenceNextNodeState::parse_base(" tail "),
            Some(Base::Tail)
        );
        assert_eq!(SequenceNextNodeState::parse_base("invalid"), None);
        assert_eq!(SequenceNextNodeState::parse_base(""), None);
    }

    // --- Empty / edge cases ---

    #[test]
    fn test_empty_state() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 2;
        assert_eq!(state.finalize(), None);
    }

    #[test]
    fn test_zero_steps() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 0;
        state.update(make_event(100, "A", true, &[true]));
        assert_eq!(state.finalize(), None);
    }

    // --- Forward + Head ---

    #[test]
    fn test_forward_head_basic() {
        // Events: A → B → C → D → E
        // Pattern: event1=A, event2=B
        // base_condition: page = 'A'
        // Expected: C (next after B)
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::Head);
        state.num_steps = 2;

        state.update(make_event(1, "A", true, &[true, false]));
        state.update(make_event(2, "B", false, &[false, true]));
        state.update(make_event(3, "C", false, &[false, false]));
        state.update(make_event(4, "D", false, &[false, false]));

        assert_eq!(state.finalize(), Some("C".to_string()));
    }

    #[test]
    fn test_forward_head_no_base_condition() {
        // No event satisfies base_condition
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::Head);
        state.num_steps = 1;

        state.update(make_event(1, "A", false, &[true]));
        state.update(make_event(2, "B", false, &[false]));

        assert_eq!(state.finalize(), None);
    }

    #[test]
    fn test_forward_head_match_at_end() {
        // Match completes at the last event — no next event
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::Head);
        state.num_steps = 2;

        state.update(make_event(1, "A", true, &[true, false]));
        state.update(make_event(2, "B", false, &[false, true]));

        assert_eq!(state.finalize(), None);
    }

    // --- Forward + Tail ---

    #[test]
    fn test_forward_tail_is_structurally_none() {
        // ClickHouse parity: `tail` anchors at the literal LAST event. A
        // forward chain from the tail ends at or past the last event, so the
        // "next node" is always out of bounds -> NULL (even when the tail
        // satisfies base_condition and event1).
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::Tail);
        state.num_steps = 1;

        state.update(make_event(1, "A", false, &[false]));
        state.update(make_event(2, "B", true, &[true])); // tail: base + event1

        assert_eq!(state.finalize(), None);
    }

    #[test]
    fn test_forward_tail_not_base_is_none() {
        // ClickHouse parity: when the literal last event does not satisfy
        // base_condition, `tail` produces no anchor at all — earlier
        // base-condition events are NOT considered.
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::Tail);
        state.num_steps = 2;

        state.update(make_event(1, "A", true, &[true, false]));
        state.update(make_event(2, "B", false, &[false, true]));
        state.update(make_event(3, "E", false, &[false, false])); // tail, not base

        assert_eq!(state.finalize(), None);
    }

    // --- Forward + FirstMatch ---

    #[test]
    fn test_forward_first_match_basic() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 2;

        // First event satisfying base + event1 anchors the chain; event2
        // matches at the immediately following position.
        state.update(make_event(1, "X", false, &[false, false]));
        state.update(make_event(2, "A", true, &[true, false]));
        state.update(make_event(3, "B", false, &[false, true]));
        state.update(make_event(4, "C", false, &[false, false]));

        assert_eq!(state.finalize(), Some("C".to_string()));
    }

    #[test]
    fn test_forward_first_match_single_anchor_no_retry() {
        // ClickHouse parity: getBaseIndex selects ONE anchor (the first event
        // satisfying base + event1). If the chain fails at that anchor, the
        // result is NULL — later anchors are not tried.
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 2;

        state.update(make_event(1, "A", true, &[true, false]));
        state.update(make_event(2, "X", false, &[false, false])); // breaks the chain
        state.update(make_event(3, "A", true, &[true, false]));
        state.update(make_event(4, "B", false, &[false, true]));
        state.update(make_event(5, "C", false, &[false, false]));

        assert_eq!(state.finalize(), None);
    }

    #[test]
    fn test_forward_first_match_returns_first() {
        // Two possible matches; should return first
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 1;

        state.update(make_event(1, "A", true, &[true]));
        state.update(make_event(2, "B", false, &[false]));
        state.update(make_event(3, "C", true, &[true]));
        state.update(make_event(4, "D", false, &[false]));

        assert_eq!(state.finalize(), Some("B".to_string()));
    }

    // --- Forward + LastMatch ---

    #[test]
    fn test_forward_last_match_returns_last() {
        // Two possible matches; should return last
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::LastMatch);
        state.num_steps = 1;

        state.update(make_event(1, "A", true, &[true]));
        state.update(make_event(2, "B", false, &[false]));
        state.update(make_event(3, "C", true, &[true]));
        state.update(make_event(4, "D", false, &[false]));

        assert_eq!(state.finalize(), Some("D".to_string()));
    }

    // --- Backward + Tail ---

    #[test]
    fn test_backward_tail_basic() {
        // Events: A(1) → B(2) → C(3) → D(4) → E(5)
        // Pattern: event1=E, event2=D (backward: event1 at later ts, event2 at earlier)
        // base_condition: page = 'E' (at position 4)
        // Backward from tail: match event1=E at pos 4, event2=D at pos 3
        // Return event before earliest match (pos 3) = pos 2 = C
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::Tail);
        state.num_steps = 2;

        state.update(make_event(1, "A", false, &[false, false]));
        state.update(make_event(2, "B", false, &[false, false]));
        state.update(make_event(3, "C", false, &[false, true])); // event2 = D-condition
        state.update(make_event(4, "D", false, &[false, true])); // event2 = D-condition
        state.update(make_event(5, "E", true, &[true, false])); // event1 = E-condition, base=true

        // event1 matches at pos 4 (E), event2 matches at pos 3 (D)
        // Event before earliest (pos 3) = pos 2 (C)
        assert_eq!(state.finalize(), Some("C".to_string()));
    }

    #[test]
    fn test_backward_tail_no_previous() {
        // Match starts at position 0 — no event before it
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::Tail);
        state.num_steps = 1;

        state.update(make_event(1, "A", true, &[true]));

        assert_eq!(state.finalize(), None);
    }

    // --- Backward + Head ---

    #[test]
    fn test_backward_head_is_structurally_none() {
        // ClickHouse parity: `head` anchors at the literal FIRST event. A
        // backward chain from the head would need a node before index 0,
        // which never exists -> NULL (even when the head matches).
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::Head);
        state.num_steps = 1;

        state.update(make_event(1, "A", true, &[true])); // head: base + event1
        state.update(make_event(2, "B", false, &[false]));

        assert_eq!(state.finalize(), None);
    }

    // --- Backward + FirstMatch ---

    #[test]
    fn test_backward_first_match_basic() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 2;

        state.update(make_event(1, "A", false, &[false, false]));
        state.update(make_event(2, "B", false, &[false, true])); // event2
        state.update(make_event(3, "C", true, &[true, false])); // event1, base
        state.update(make_event(4, "D", false, &[false, true])); // event2
        state.update(make_event(5, "E", true, &[true, false])); // event1, base

        // first_match scans ASCENDING (ClickHouse getBaseIndex): the first
        // event with base + event1 is C (pos 2). Backward chain: event1 at
        // pos 2, event2 at pos 1 (B). Next node backward = pos 0 = A.
        assert_eq!(state.finalize(), Some("A".to_string()));
    }

    // --- Backward + LastMatch ---

    #[test]
    fn test_backward_last_match_basic() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::LastMatch);
        state.num_steps = 2;

        state.update(make_event(1, "A", false, &[false, false]));
        state.update(make_event(2, "B", false, &[false, true])); // event2
        state.update(make_event(3, "C", true, &[true, false])); // event1, base
        state.update(make_event(4, "D", false, &[false, true])); // event2
        state.update(make_event(5, "E", true, &[true, false])); // event1, base

        // last_match takes the LAST event with base + event1: E (pos 4).
        // Backward chain: event1 at pos 4, event2 at pos 3 (D). Next node
        // backward = pos 2 = C.
        assert_eq!(state.finalize(), Some("C".to_string()));
    }

    // --- Multi-step patterns ---

    #[test]
    fn test_forward_three_step_pattern() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 3;

        state.update(make_event(1, "Home", true, &[true, false, false]));
        state.update(make_event(2, "Product", false, &[false, true, false]));
        state.update(make_event(3, "Cart", false, &[false, false, true]));
        state.update(make_event(4, "Checkout", false, &[false, false, false]));

        assert_eq!(state.finalize(), Some("Checkout".to_string()));
    }

    #[test]
    fn test_forward_three_step_incomplete() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 3;

        state.update(make_event(1, "Home", true, &[true, false, false]));
        state.update(make_event(2, "Product", false, &[false, true, false]));
        // No event3 match

        assert_eq!(state.finalize(), None);
    }

    // --- Unsorted input ---

    #[test]
    fn test_unsorted_input() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 2;

        // Insert out of timestamp order
        state.update(make_event(3, "C", false, &[false, false]));
        state.update(make_event(1, "A", true, &[true, false]));
        state.update(make_event(2, "B", false, &[false, true]));

        assert_eq!(state.finalize(), Some("C".to_string()));
    }

    // --- Single-step pattern ---

    #[test]
    fn test_single_step_forward() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 1;

        state.update(make_event(1, "A", true, &[true]));
        state.update(make_event(2, "B", false, &[false]));

        assert_eq!(state.finalize(), Some("B".to_string()));
    }

    #[test]
    fn test_single_step_backward() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 1;

        state.update(make_event(1, "A", false, &[false]));
        state.update(make_event(2, "B", true, &[true]));

        assert_eq!(state.finalize(), Some("A".to_string()));
    }

    // --- NULL values ---

    #[test]
    fn test_null_value_returned() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 1;

        state.update(make_event(1, "A", true, &[true]));
        state.update(make_null_event(2, false, &[false]));

        // Next event has NULL value
        assert_eq!(state.finalize(), None);
    }

    #[test]
    fn test_null_value_event_can_be_a_chain_step() {
        // A NULL node value does not block matching — conditions do. Here the
        // NULL-value event itself satisfies event2, so the chain completes
        // and the next node is returned.
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 2;

        state.update(make_event(1, "A", true, &[true, false]));
        state.update(make_null_event(2, false, &[false, true])); // event2, NULL value
        state.update(make_event(3, "B", false, &[false, false]));

        assert_eq!(state.finalize(), Some("B".to_string()));
    }

    // --- Combine tests ---

    #[test]
    fn test_combine_basic() {
        let mut a = SequenceNextNodeState::new();
        a.direction = Some(Direction::Forward);
        a.base = Some(Base::FirstMatch);
        a.num_steps = 2;
        a.update(make_event(1, "A", true, &[true, false]));

        let mut b = SequenceNextNodeState::new();
        b.update(make_event(2, "B", false, &[false, true]));
        b.update(make_event(3, "C", false, &[false, false]));

        let mut combined = a.combine(&b);
        combined.num_steps = 2;
        assert_eq!(combined.finalize(), Some("C".to_string()));
    }

    #[test]
    fn test_combine_in_place_basic() {
        let mut a = SequenceNextNodeState::new();
        a.direction = Some(Direction::Forward);
        a.base = Some(Base::FirstMatch);
        a.num_steps = 2;
        a.update(make_event(1, "A", true, &[true, false]));

        let mut b = SequenceNextNodeState::new();
        b.update(make_event(2, "B", false, &[false, true]));
        b.update(make_event(3, "C", false, &[false, false]));

        a.combine_in_place(&b);
        assert_eq!(a.events.len(), 3);
        assert_eq!(a.finalize(), Some("C".to_string()));
    }

    #[test]
    fn test_combine_preserves_direction_and_base() {
        let mut a = SequenceNextNodeState::new();
        a.direction = Some(Direction::Backward);
        a.base = Some(Base::Tail);
        a.num_steps = 1;

        let b = SequenceNextNodeState::new();

        a.combine_in_place(&b);
        assert_eq!(a.direction, Some(Direction::Backward));
        assert_eq!(a.base, Some(Base::Tail));
    }

    #[test]
    fn test_combine_takes_direction_from_other() {
        let mut a = SequenceNextNodeState::new();
        let mut b = SequenceNextNodeState::new();
        b.direction = Some(Direction::Backward);
        b.base = Some(Base::LastMatch);
        b.num_steps = 3;

        a.combine_in_place(&b);
        assert_eq!(a.direction, Some(Direction::Backward));
        assert_eq!(a.base, Some(Base::LastMatch));
        assert_eq!(a.num_steps, 3);
    }

    #[test]
    fn test_combine_both_empty() {
        let a = SequenceNextNodeState::new();
        let b = SequenceNextNodeState::new();
        let combined = a.combine(&b);
        assert!(combined.events.is_empty());
        assert!(combined.direction.is_none());
        assert!(combined.base.is_none());
    }

    // --- Events not satisfying any step condition still stored ---

    #[test]
    fn test_events_without_conditions_stored() {
        // Unlike other functions, ALL events are stored (they could be the next node)
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 1;

        state.update(make_event(1, "A", true, &[true]));
        state.update(make_event(2, "B", false, &[])); // no conditions but stored

        assert_eq!(state.events.len(), 2);
        assert_eq!(state.finalize(), Some("B".to_string()));
    }

    // --- set_direction / set_base only on first call ---

    #[test]
    fn test_set_direction_only_first() {
        let mut state = SequenceNextNodeState::new();
        state.set_direction(Direction::Forward);
        state.set_direction(Direction::Backward); // ignored
        assert_eq!(state.direction, Some(Direction::Forward));
    }

    #[test]
    fn test_set_base_only_first() {
        let mut state = SequenceNextNodeState::new();
        state.set_base(Base::Head);
        state.set_base(Base::Tail); // ignored
        assert_eq!(state.base, Some(Base::Head));
    }

    // --- Default direction/base ---

    #[test]
    fn test_default_direction_and_base() {
        // When direction/base not set, defaults to Forward/FirstMatch
        let mut state = SequenceNextNodeState::new();
        state.num_steps = 1;
        state.update(make_event(1, "A", true, &[true]));
        state.update(make_event(2, "B", false, &[false]));

        assert_eq!(state.finalize(), Some("B".to_string()));
    }

    // --- Gap events (events between matched steps) ---

    #[test]
    fn test_forward_gap_events_break_the_chain() {
        // ClickHouse parity: the chain must match CONSECUTIVE events.
        // eventK must hold at position base+K; interleaved non-matching
        // events break the chain.
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 2;

        state.update(make_event(1, "A", true, &[true, false]));
        state.update(make_event(2, "X", false, &[false, false])); // gap
        state.update(make_event(3, "Y", false, &[false, false])); // gap
        state.update(make_event(4, "B", false, &[false, true]));
        state.update(make_event(5, "C", false, &[false, false]));

        assert_eq!(state.finalize(), None);
    }

    // --- Same timestamp ---

    #[test]
    fn test_same_timestamp_events() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 2;

        state.update(make_event(100, "A", true, &[true, false]));
        state.update(make_event(100, "B", false, &[false, true]));
        state.update(make_event(100, "C", false, &[false, false]));

        assert_eq!(state.finalize(), Some("C".to_string()));
    }

    // --- Backward three-step ---

    #[test]
    fn test_backward_three_step() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::Tail);
        state.num_steps = 3;

        state.update(make_event(1, "A", false, &[false, false, false]));
        state.update(make_event(2, "B", false, &[false, false, true])); // event3
        state.update(make_event(3, "C", false, &[false, true, false])); // event2
        state.update(make_event(4, "D", true, &[true, false, false])); // event1 + base

        // Backward from tail (pos 3): event1 at pos 3, event2 at pos 2, event3 at pos 1
        // Earliest matched = pos 1; event before = pos 0 = A
        assert_eq!(state.finalize(), Some("A".to_string()));
    }

    // --- No match ---

    #[test]
    fn test_no_match_forward() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 2;

        state.update(make_event(1, "A", true, &[true, false]));
        // No event2 match
        state.update(make_event(2, "B", false, &[false, false]));

        assert_eq!(state.finalize(), None);
    }

    #[test]
    fn test_no_match_backward() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::Tail);
        state.num_steps = 2;

        state.update(make_event(1, "A", false, &[false, false]));
        state.update(make_event(2, "B", true, &[true, false]));
        // No event2 match before pos 1

        assert_eq!(state.finalize(), None);
    }

    // --- Head/Tail interaction with forward/backward ---

    #[test]
    fn test_forward_head_skips_later_base_events() {
        // Two base_condition events; head picks the first one
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::Head);
        state.num_steps = 1;

        // First base event: no event1 match
        state.update(make_event(1, "X", true, &[false]));
        state.update(make_event(2, "Y", false, &[false]));
        // Second base event: has event1 match
        state.update(make_event(3, "A", true, &[true]));
        state.update(make_event(4, "B", false, &[false]));

        // Head = pos 0 (X), event1 not matched → None
        assert_eq!(state.finalize(), None);
    }

    #[test]
    fn test_stored_event_size() {
        // The per-event record kept in a state; the docs quote 24 bytes.
        assert_eq!(std::mem::size_of::<StoredEvent>(), 24);
    }

    #[test]
    fn test_combine_appends_events_and_keeps_their_values_readable() {
        let mut a = SequenceNextNodeState::new();
        a.direction = Some(Direction::Forward);
        a.base = Some(Base::FirstMatch);
        a.num_steps = 1;
        a.update(make_event(1, "A", true, &[true]));

        let mut b = SequenceNextNodeState::new();
        b.update(make_event(2, "B", false, &[false]));

        a.combine_in_place(&b);
        assert_eq!(a.events.len(), 2);
        assert_eq!(a.finalize(), Some("B".to_string()));
    }

    /// Values are arbitrary bytes of a `VARCHAR`: an embedded NUL neither ends
    /// the string nor changes its length.
    #[test]
    fn test_value_with_embedded_nul_is_returned_whole() {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 1;
        state.update(make_event(1, "A", true, &[true]));
        state.update(make_event(2, "hello\0world", false, &[false]));
        assert_eq!(state.finalize().as_deref(), Some("hello\0world"));
    }

    #[test]
    fn test_empty_string_value() {
        // Edge case: empty string should be stored and returned correctly
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 1;

        state.update(NextNodeEvent {
            timestamp_us: 1,
            value: Some(Arc::from("")),
            base_condition: true,
            conditions: 1,
        });
        state.update(NextNodeEvent {
            timestamp_us: 2,
            value: Some(Arc::from("")),
            base_condition: false,
            conditions: 0,
        });

        assert_eq!(state.finalize(), Some(String::new()));
    }

    #[test]
    fn test_unicode_string_value() {
        // Edge case: Unicode strings should be preserved through Arc<str>
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 1;

        state.update(NextNodeEvent {
            timestamp_us: 1,
            value: Some(Arc::from("hello")),
            base_condition: true,
            conditions: 1,
        });
        state.update(NextNodeEvent {
            timestamp_us: 2,
            value: Some(Arc::from("world")),
            base_condition: false,
            conditions: 0,
        });

        assert_eq!(state.finalize(), Some("world".to_string()));
    }

    #[test]
    fn test_long_string_value() {
        // Edge case: long strings (>1KB) should work correctly
        let long_value: String = "x".repeat(2048);
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 1;

        state.update(make_event(1, "A", true, &[true]));
        state.update(NextNodeEvent {
            timestamp_us: 2,
            value: Some(Arc::from(long_value.as_str())),
            base_condition: false,
            conditions: 0,
        });

        let result = state.finalize();
        assert_eq!(result.as_deref(), Some(long_value.as_str()));
    }

    #[test]
    fn test_32_conditions_with_rc_str() {
        // Verify 32-condition support works with Arc<str> values
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 32;

        // Event with all 32 conditions set
        state.update(NextNodeEvent {
            timestamp_us: 1,
            value: Some(Arc::from("start")),
            base_condition: true,
            conditions: 0xFFFF_FFFF,
        });
        state.update(NextNodeEvent {
            timestamp_us: 2,
            value: Some(Arc::from("result")),
            base_condition: false,
            conditions: 0,
        });

        // With 32 steps and all conditions set on one event, only step 0
        // matches at position 0. Steps 1-31 need separate events.
        // This tests that the condition bitmask works correctly with Arc<str>.
        // (Full match won't happen with just one event for 32 steps, so None)
        assert_eq!(state.finalize(), None);
    }

    #[test]
    fn test_combine_chain_three_states() {
        // Verify combine chain with 3 states preserves all Arc<str> values
        let mut s1 = SequenceNextNodeState::new();
        s1.direction = Some(Direction::Forward);
        s1.base = Some(Base::FirstMatch);
        s1.num_steps = 3;
        s1.update(make_event(1, "Home", true, &[true, false, false]));

        let mut s2 = SequenceNextNodeState::new();
        s2.update(make_event(2, "Product", false, &[false, true, false]));

        let mut s3 = SequenceNextNodeState::new();
        s3.update(make_event(3, "Cart", false, &[false, false, true]));
        s3.update(make_event(4, "Checkout", false, &[false, false, false]));

        s1.combine_in_place(&s2);
        s1.combine_in_place(&s3);

        assert_eq!(s1.events.len(), 4);
        assert_eq!(s1.finalize(), Some("Checkout".to_string()));
    }

    #[test]
    fn test_mixed_null_and_rc_values_in_combine() {
        // Verify combine handles mixed null/non-null Arc<str> values correctly
        let mut a = SequenceNextNodeState::new();
        a.direction = Some(Direction::Forward);
        a.base = Some(Base::FirstMatch);
        a.num_steps = 2;
        a.update(make_event(1, "A", true, &[true, false]));

        let mut b = SequenceNextNodeState::new();
        b.update(make_null_event(2, false, &[false, true])); // event2, NULL value
        b.update(make_event(3, "B", false, &[false, false]));
        b.update(make_event(4, "C", false, &[false, false]));

        a.combine_in_place(&b);
        // Chain: A (event1) -> NULL-value event (event2); next node is B.
        assert_eq!(a.finalize(), Some("B".to_string()));
    }

    // --- Session 11: DuckDB zero-initialized target combine tests ---

    #[test]
    fn test_combine_in_place_zero_target_propagates_all_fields() {
        // DuckDB's segment tree: fresh target + configured source
        let mut target = SequenceNextNodeState::new(); // zero-initialized
        let mut source = SequenceNextNodeState::new();
        source.direction = Some(Direction::Forward);
        source.base = Some(Base::FirstMatch);
        source.num_steps = 2;
        source.update(make_event(1, "A", true, &[true, false]));
        source.update(make_event(2, "B", false, &[false, true]));
        source.update(make_event(3, "C", false, &[false, false]));

        target.combine_in_place(&source);
        assert_eq!(target.direction, Some(Direction::Forward));
        assert_eq!(target.base, Some(Base::FirstMatch));
        assert_eq!(target.num_steps, 2);
        assert_eq!(target.finalize(), Some("C".to_string()));
    }

    #[test]
    fn test_combine_in_place_zero_target_backward_direction() {
        let mut target = SequenceNextNodeState::new();
        let mut source = SequenceNextNodeState::new();
        source.direction = Some(Direction::Backward);
        source.base = Some(Base::Tail);
        source.num_steps = 1;
        source.update(make_event(1, "A", false, &[false]));
        source.update(make_event(2, "B", true, &[true]));

        target.combine_in_place(&source);
        assert_eq!(target.direction, Some(Direction::Backward));
        assert_eq!(target.base, Some(Base::Tail));
        assert_eq!(target.finalize(), Some("A".to_string()));
    }

    #[test]
    fn test_combine_in_place_zero_target_chain_finalize() {
        let mut target = SequenceNextNodeState::new();
        let mut s1 = SequenceNextNodeState::new();
        s1.direction = Some(Direction::Forward);
        s1.base = Some(Base::FirstMatch);
        s1.num_steps = 3;
        s1.update(make_event(1, "Home", true, &[true, false, false]));

        let mut s2 = SequenceNextNodeState::new();
        s2.update(make_event(2, "Product", false, &[false, true, false]));

        let mut s3 = SequenceNextNodeState::new();
        s3.update(make_event(3, "Cart", false, &[false, false, true]));
        s3.update(make_event(4, "Checkout", false, &[false, false, false]));

        target.combine_in_place(&s1);
        target.combine_in_place(&s2);
        target.combine_in_place(&s3);
        assert_eq!(target.direction, Some(Direction::Forward));
        assert_eq!(target.num_steps, 3);
        assert_eq!(target.finalize(), Some("Checkout".to_string()));
    }

    #[test]
    fn test_combine_in_place_existing_fields_not_overwritten() {
        let mut target = SequenceNextNodeState::new();
        target.direction = Some(Direction::Forward);
        target.base = Some(Base::Head);
        target.num_steps = 2;

        let mut source = SequenceNextNodeState::new();
        source.direction = Some(Direction::Backward);
        source.base = Some(Base::Tail);
        source.num_steps = 5;

        target.combine_in_place(&source);
        assert_eq!(target.direction, Some(Direction::Forward));
        assert_eq!(target.base, Some(Base::Head));
        assert_eq!(target.num_steps, 2);
    }

    #[test]
    fn test_combine_zero_target_propagates_all_fields() {
        let target = SequenceNextNodeState::new();
        let mut source = SequenceNextNodeState::new();
        source.direction = Some(Direction::Backward);
        source.base = Some(Base::LastMatch);
        source.num_steps = 4;
        source.update(make_event(1, "A", true, &[true]));

        let combined = target.combine(&source);
        assert_eq!(combined.direction, Some(Direction::Backward));
        assert_eq!(combined.base, Some(Base::LastMatch));
        assert_eq!(combined.num_steps, 4);
        assert_eq!(combined.events.len(), 1);
    }

    // ── Coverage gap: direction × base edge cases ──

    #[test]
    fn test_backward_tail_single_match_with_previous() {
        // Backward + Tail: the anchor is the literal LAST event (which must
        // satisfy base_condition); event1 matches there and the node before
        // the chain is returned.
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::Tail);
        state.num_steps = 1;
        state.update(make_event(1, "A", false, &[false]));
        state.update(make_event(2, "B", false, &[false]));
        state.update(make_event(3, "C", true, &[true])); // tail: base + event1

        // Chain matches at the tail (pos 2); next node backward = pos 1 = B.
        assert_eq!(state.finalize(), Some("B".to_string()));
    }

    #[test]
    fn test_backward_tail_match_at_start_no_previous() {
        // Backward + Tail: match at first position, no previous event.
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::Tail);
        state.num_steps = 1;
        state.update(make_event(1, "A", true, &[true])); // base + event1 at pos 0
        state.update(make_event(2, "B", false, &[false]));
        // Backward from tail: last base is A at pos 0, no event before → None
        assert_eq!(state.finalize(), None);
    }

    #[test]
    fn test_no_base_condition_events_returns_none() {
        // No events have base_condition=true → no match possible.
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Forward);
        state.base = Some(Base::FirstMatch);
        state.num_steps = 1;
        state.update(make_event(1, "A", false, &[true]));
        state.update(make_event(2, "B", false, &[true]));
        // base_condition is false for all events
        assert_eq!(state.finalize(), None);
    }

    #[test]
    fn test_backward_last_match_unsorted_input() {
        // Unsorted events should be sorted before matching.
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::LastMatch);
        state.num_steps = 1;
        // Insert out of order
        state.update(make_event(3, "C", false, &[false]));
        state.update(make_event(1, "A", true, &[true])); // base + event1
        state.update(make_event(2, "B", false, &[false]));
        // After sort: A(1) → B(2) → C(3)
        // LastMatch backward: last base at pos 0 (A), event1 at pos 0
        // backward → event before pos 0 = None
        assert_eq!(state.finalize(), None);
    }

    #[test]
    fn test_backward_head_anchor_is_literal_first_event() {
        // ClickHouse parity: `head` is the literal first event regardless of
        // which later events satisfy base_condition. Here the first event is
        // not a base event, so there is no anchor at all.
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(Direction::Backward);
        state.base = Some(Base::Head);
        state.num_steps = 1;
        state.update(make_event(1, "A", false, &[false])); // head, not base
        state.update(make_event(2, "B", true, &[true]));
        state.update(make_event(3, "C", true, &[true]));
        state.update(make_event(4, "D", false, &[false]));
        assert_eq!(state.finalize(), None);
    }
}

/// Tests written for mutants cargo-mutants found surviving: each pins a
/// behaviour that one operator change would alter.
#[cfg(test)]
mod mutation_tests {
    use super::*;

    fn event(ts: i64, value: &str, base: bool, conditions: u32) -> NextNodeEvent {
        NextNodeEvent::new(ts, Some(Arc::from(value)), base, conditions)
    }

    fn state(
        direction: Direction,
        base: Base,
        steps: usize,
        events: Vec<NextNodeEvent>,
    ) -> SequenceNextNodeState {
        let mut state = SequenceNextNodeState::new();
        state.direction = Some(direction);
        state.base = Some(base);
        state.num_steps = steps;
        for e in events {
            state.update(e);
        }
        state
    }

    /// `first_match` anchors on the first event satisfying the base
    /// condition and `event1`, skipping one that satisfies only the base.
    #[test]
    fn first_match_needs_event1() {
        let mut s = state(
            Direction::Forward,
            Base::FirstMatch,
            1,
            vec![
                event(0, "A", true, 0),
                event(1, "B", true, 1),
                event(2, "C", false, 0),
            ],
        );
        assert_eq!(s.finalize().as_deref(), Some("C"));
    }

    /// `last_match` anchors on the last event satisfying both the base
    /// condition and `event1` (B), not on one satisfying either (C or D).
    #[test]
    fn last_match_needs_base_and_event1() {
        let mut s = state(
            Direction::Backward,
            Base::LastMatch,
            1,
            vec![
                event(0, "A", false, 0),
                event(1, "B", true, 1),
                event(2, "C", true, 0),
                event(3, "D", false, 1),
            ],
        );
        assert_eq!(s.finalize().as_deref(), Some("A"));
    }

    /// A backward chain fails when an earlier step does not hold.
    #[test]
    fn backward_chain_checks_every_step() {
        let mut s = state(
            Direction::Backward,
            Base::Tail,
            2,
            vec![
                event(0, "A", false, 0),
                event(1, "B", false, 0),
                event(2, "C", true, 1),
            ],
        );
        assert_eq!(s.finalize(), None);
    }

    /// Combining with a fresh state keeps the step count.
    #[test]
    fn combine_with_fresh_state_keeps_num_steps() {
        let s = state(
            Direction::Forward,
            Base::Head,
            1,
            vec![event(0, "A", true, 1), event(1, "B", false, 0)],
        );
        let mut combined = s.combine(&SequenceNextNodeState::new());
        assert_eq!(combined.finalize().as_deref(), Some("B"));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn forward_first_match_with_match_returns_some(
            num_prefix_events in 0..20usize,
        ) {
            // Any number of non-qualifying PREFIX events must not disturb
            // first_match anchoring; the consecutive chain that follows
            // matches and the next node is returned (ClickHouse semantics:
            // the chain itself must be consecutive, the anchor search skips
            // non-qualifying events).
            let mut state = SequenceNextNodeState::new();
            state.direction = Some(Direction::Forward);
            state.base = Some(Base::FirstMatch);
            state.num_steps = 2;

            for i in 0..num_prefix_events {
                state.update(NextNodeEvent {
                    timestamp_us: i64::try_from(i).unwrap(),
                    value: Some(Arc::from(format!("prefix_{i}").as_str())),
                    base_condition: false,
                    conditions: 0,
                });
            }

            let prefix_ts = i64::try_from(num_prefix_events).unwrap();
            state.update(NextNodeEvent {
                timestamp_us: prefix_ts,
                value: Some(Arc::from("start")),
                base_condition: true,
                conditions: 1, // event1
            });

            state.update(NextNodeEvent {
                timestamp_us: prefix_ts + 1,
                value: Some(Arc::from("matched")),
                base_condition: false,
                conditions: 2, // event2 (consecutive with event1)
            });

            state.update(NextNodeEvent {
                timestamp_us: prefix_ts + 2,
                value: Some(Arc::from("result")),
                base_condition: false,
                conditions: 0,
            });

            let result = state.finalize();
            prop_assert_eq!(result, Some("result".to_string()));
        }

        #[test]
        fn no_match_without_base_condition(
            num_events in 1..=20usize,
        ) {
            let mut state = SequenceNextNodeState::new();
            state.direction = Some(Direction::Forward);
            state.base = Some(Base::FirstMatch);
            state.num_steps = 1;

            for i in 0..num_events {
                state.update(NextNodeEvent {
                    timestamp_us: i64::try_from(i).unwrap(),
                    value: Some(Arc::from(format!("evt_{i}").as_str())),
                    base_condition: false, // no base condition satisfied
                    conditions: 1,
                });
            }

            prop_assert!(state.finalize().is_none());
        }

        /// Differential oracle: O(N) anchor + top-K selection (both the
        /// read-only `k <= 4` stack path and the `k > 4` partition +
        /// `select_nth_unstable_by` path) must match the full-sort reference
        /// identically across all 8 `(Direction, Base)` pairs, heavy timestamp
        /// ties, duplicate identical events, NULL / inline / external strings,
        /// and repeated `finalize_str()` calls.
        #[test]
        fn linear_selection_matches_full_sort_reference(
            dir_idx in 0usize..2,
            base_idx in 0usize..4,
            num_steps in 1usize..=8,
            rows in prop::collection::vec(
                (
                    -3i64..=3,             // heavy timestamp collisions
                    0u8..7,                // NULL, inline (<= 10 B), and external (> 10 B)
                    any::<bool>(),         // base_condition
                    0u32..=255u32,         // 8 condition bits
                ),
                0..24,
            ),
        ) {
            const VALUES: [Option<&str>; 7] = [
                None,
                Some("a"),
                Some("b"),
                Some("0123456789"),
                Some("external_value_alpha"),
                Some("external_value_beta"),
                Some("external_value_alpha"), // intentional duplicate external value
            ];
            let direction = if dir_idx == 0 {
                Direction::Forward
            } else {
                Direction::Backward
            };
            let base = match base_idx {
                0 => Base::Head,
                1 => Base::Tail,
                2 => Base::FirstMatch,
                _ => Base::LastMatch,
            };

            let mut fast = SequenceNextNodeState::new();
            fast.direction = Some(direction);
            fast.base = Some(base);
            fast.num_steps = num_steps;
            for (ts, val_idx, base_cond, conds) in rows {
                fast.try_push(ts, VALUES[usize::from(val_idx)], base_cond, conds)
                    .unwrap();
            }
            let mut reference = fast.clone();

            let expected = reference.finalize_str_reference_sort().map(str::to_owned);
            let actual_first = fast.finalize_str().map(str::to_owned);
            let actual_second = fast.finalize_str().map(str::to_owned);

            prop_assert_eq!(&actual_first, &expected);
            prop_assert_eq!(&actual_second, &expected);
        }
    }

    #[test]
    fn has_anchor_short_circuit_and_combine_propagation() {
        // Events with only base_condition OR only event1 (never both on the
        // same event) cannot form an anchor in any (Direction, Base) mode.
        let mut no_anchor = SequenceNextNodeState::new();
        no_anchor.num_steps = 1;
        no_anchor.try_push(10, Some("a"), true, 0b00).unwrap();
        no_anchor.try_push(20, Some("b"), false, 0b01).unwrap();
        no_anchor.try_push(30, Some("c"), false, 0b10).unwrap();
        assert!(!no_anchor.has_anchor);
        for dir in [Direction::Forward, Direction::Backward] {
            for base in [Base::Head, Base::Tail, Base::FirstMatch, Base::LastMatch] {
                let mut s = no_anchor.clone();
                s.direction = Some(dir);
                s.base = Some(base);
                assert_eq!(s.finalize_str(), None);
            }
        }

        // Combining with an anchor-bearing partial state propagates `has_anchor`
        // in both merge orders.
        let mut with_anchor = SequenceNextNodeState::new();
        with_anchor.direction = Some(Direction::Forward);
        with_anchor.base = Some(Base::FirstMatch);
        with_anchor.num_steps = 1;
        with_anchor.try_push(15, Some("start"), true, 0b01).unwrap();
        assert!(with_anchor.has_anchor);

        let mut merged_ab = no_anchor.clone();
        merged_ab.try_combine_in_place(&with_anchor).unwrap();
        assert!(merged_ab.has_anchor);
        assert_eq!(merged_ab.finalize_str(), Some("b"));

        let mut merged_ba = with_anchor.clone();
        merged_ba.try_combine_in_place(&no_anchor).unwrap();
        assert!(merged_ba.has_anchor);
        assert_eq!(merged_ba.finalize_str(), Some("b"));
    }
}
