// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! `window_funnel` — Aggregate function for conversion funnel analysis.
//!
//! Searches for the longest chain of events `cond1 -> cond2 -> ... -> condN`
//! where each subsequent event occurs within `window_size` of the **first**
//! event in the chain. Returns an integer 0..N indicating the max step reached.
//!
//! Follows `ClickHouse`'s `windowFunnel` (`AggregateFunctionWindowFunnel.cpp`,
//! v26.9.8.3): each event contributes one entry per condition it satisfies,
//! entries are visited in `(timestamp, condition)` order, and per funnel level
//! the chain with the latest entry is kept. Differential testing against
//! `ClickHouse` 26.9.8.3 agrees for every mode combination except where
//! `ClickHouse` itself is defective (see [`FunnelMode::STRICT_INCREASE`] and
//! [`FunnelMode::STRICT_ONCE`]).
//!
//! # SQL Usage
//!
//! ```sql
//! SELECT user_id,
//!   window_funnel(INTERVAL '1 hour', event_time,
//!     event_type = 'page_view',
//!     event_type = 'add_to_cart',
//!     event_type = 'checkout',
//!     event_type = 'purchase'
//!   ) as furthest_step
//! FROM events
//! GROUP BY user_id
//! ```
//!
//! # Modes
//!
//! Modes combine (comma-separated in SQL), as in `ClickHouse`:
//!
//! - **Default**: an event satisfying several conditions can fill several
//!   steps, including the entry event itself.
//! - **`strict_deduplication`** (also accepted as `'strict'`, which
//!   `ClickHouse` now rejects): a condition firing again for a step already
//!   reached stops the scan.
//! - **`strict_order`**: any other event between steps (one matching no
//!   condition, or a step arriving before its predecessor) stops the scan.
//! - **`strict_increase`**: a step must be strictly later than the step before
//!   it. `'timestamp_dedup'` (an extension mode) means the same.
//! - **`strict_once`**: an event fills at most one step of a chain.
//! - **`allow_reentry`** (requires `strict_order`): a step arriving before its
//!   predecessor is skipped instead of stopping the scan.

use crate::common::event::{Event, sort_events};
use crate::common::timestamp::TimestampUnit;

/// Funnel matching mode as a bitmask, controlling how strictly the event
/// sequence is enforced.
///
/// Modes are combinable: multiple modes can be active simultaneously. Each
/// mode adds an independent constraint on top of the default greedy scan.
/// This matches `ClickHouse` semantics where mode strings are additive.
///
/// # Bitmask Layout
///
/// ```text
/// Bit 0 (0x01): STRICT_DEDUPLICATION (ClickHouse: 'strict_deduplication'; 'strict' alias)
/// Bit 1 (0x02): STRICT_ORDER         (ClickHouse: 'strict_order')
/// Bit 2 (0x04): TIMESTAMP_DEDUP      (Extension: 'timestamp_dedup')
/// Bit 3 (0x08): STRICT_INCREASE      (ClickHouse: 'strict_increase')
/// Bit 4 (0x10): STRICT_ONCE          (ClickHouse: 'strict_once')
/// Bit 5 (0x20): ALLOW_REENTRY        (ClickHouse: 'allow_reentry')
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FunnelMode(u8);

impl FunnelMode {
    /// Default mode: no constraints beyond the basic greedy scan.
    pub const DEFAULT: Self = Self(0);

    /// `'strict_deduplication'`: a condition firing again for a step that has
    /// already been reached (by any chain, even one whose window has passed)
    /// stops the scan. `'strict'` is accepted as an alias for backward
    /// compatibility; `ClickHouse` 26.9 rejects it.
    pub const STRICT_DEDUPLICATION: Self = Self(0x01);

    /// `'strict_order'`: once a chain has been entered, an event matching no
    /// condition, or a step arriving before its predecessor has been reached,
    /// stops the scan. A repeated entry or step does not.
    pub const STRICT_ORDER: Self = Self(0x02);

    /// **Extension mode** `'timestamp_dedup'` (not in `ClickHouse`): a step
    /// cannot be filled at the timestamp of the step before it, which is
    /// exactly [`STRICT_INCREASE`](Self::STRICT_INCREASE); kept as an alias.
    pub const TIMESTAMP_DEDUP: Self = Self(0x04);

    /// `'strict_increase'`: each step must be strictly later than the step
    /// before it, checked for every step (so one event cannot fill two).
    ///
    /// Without `strict_once`, `ClickHouse` keeps a single chain per level and
    /// loses a valid chain when a later one overwrites it (rows `c1@0, c1@1,
    /// c2@1` give 1 instead of 2). This implementation keeps the best chain
    /// that ends before each timestamp, so it can return more steps than
    /// `ClickHouse`, or fewer combined with `strict_deduplication`, because
    /// the kept chain makes a later repeat count as one.
    pub const STRICT_INCREASE: Self = Self(0x08);

    /// `'strict_once'`: an event fills at most one step of a chain.
    ///
    /// Same-timestamp events are ordered by their condition bitmask, so the
    /// result does not depend on the order rows arrive in. `ClickHouse` orders
    /// them by arrival, and combined with `strict_deduplication` its result
    /// can change with row order.
    pub const STRICT_ONCE: Self = Self(0x10);

    /// `'allow_reentry'` (requires `strict_order`, as in `ClickHouse`): a step
    /// arriving before its predecessor is skipped instead of stopping the scan.
    pub const ALLOW_REENTRY: Self = Self(0x20);

    /// Creates a `FunnelMode` from a raw bitmask.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Returns the raw bitmask value.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns true if the given flag is set.
    #[must_use]
    pub const fn has(self, flag: Self) -> bool {
        self.0 & flag.0 == flag.0
    }

    /// Returns a new mode with the given flag set.
    #[must_use]
    pub const fn with(self, flag: Self) -> Self {
        Self(self.0 | flag.0)
    }

    /// Returns true if this is the default mode (no flags set).
    #[must_use]
    pub const fn is_default(self) -> bool {
        self.0 == 0
    }

    /// Parses a mode string into a single flag bit.
    ///
    /// `'strict'` and `'strict_deduplication'` both map to [`STRICT_DEDUPLICATION`](Self::STRICT_DEDUPLICATION),
    /// matching `ClickHouse` semantics where they are aliases.
    ///
    /// `'timestamp_dedup'` maps to [`TIMESTAMP_DEDUP`](Self::TIMESTAMP_DEDUP),
    /// an extension mode not present in `ClickHouse`.
    ///
    /// Returns `None` for unrecognized mode strings.
    #[must_use]
    pub fn parse_mode_str(s: &str) -> Option<Self> {
        // Case-insensitive, like `sequence_next_node`'s direction and base.
        const NAMES: [(&str, FunnelMode); 7] = [
            ("strict", FunnelMode::STRICT_DEDUPLICATION),
            ("strict_deduplication", FunnelMode::STRICT_DEDUPLICATION),
            ("strict_order", FunnelMode::STRICT_ORDER),
            ("timestamp_dedup", FunnelMode::TIMESTAMP_DEDUP),
            ("strict_increase", FunnelMode::STRICT_INCREASE),
            ("strict_once", FunnelMode::STRICT_ONCE),
            ("allow_reentry", FunnelMode::ALLOW_REENTRY),
        ];
        NAMES
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(s))
            .map(|&(_, flag)| flag)
    }

    /// Parses a comma-separated mode string into a combined `FunnelMode`.
    ///
    /// Accepts strings like `"strict_increase, strict_once"`. Whitespace around
    /// mode names is trimmed. Empty strings produce `DEFAULT` (no flags).
    ///
    /// Returns `Err` with the unrecognized mode name if any token is invalid.
    pub fn parse_modes(s: &str) -> Result<Self, String> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(Self::DEFAULT);
        }
        let mut result = Self::DEFAULT;
        for token in trimmed.split(',') {
            let mode_name = token.trim();
            if mode_name.is_empty() {
                continue;
            }
            match Self::parse_mode_str(mode_name) {
                Some(flag) => result = result.with(flag),
                None => return Err(mode_name.to_string()),
            }
        }
        Ok(result)
    }
}

impl std::fmt::Display for FunnelMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_default() {
            return write!(f, "default");
        }
        let mut first = true;
        let flags = [
            (Self::STRICT_DEDUPLICATION, "strict_deduplication"),
            (Self::STRICT_ORDER, "strict_order"),
            (Self::TIMESTAMP_DEDUP, "timestamp_dedup"),
            (Self::STRICT_INCREASE, "strict_increase"),
            (Self::STRICT_ONCE, "strict_once"),
            (Self::ALLOW_REENTRY, "allow_reentry"),
        ];
        for (flag, name) in flags {
            if self.has(flag) {
                if !first {
                    write!(f, "+")?;
                }
                write!(f, "{name}")?;
                first = false;
            }
        }
        Ok(())
    }
}

/// Maximum number of funnel steps (one per `u32` condition bit).
const MAX_STEPS: usize = crate::common::event::MAX_EVENT_CONDITIONS;

/// Where a chain records the timestamp each step was reached. `finalize`
/// needs none ([`NoPath`]); `finalize_events` needs all of them
/// ([`StepPath`]). Keeping the 256-byte path out of `finalize`'s chains keeps
/// its per-step copies small.
trait PathStore: Copy + std::fmt::Debug {
    fn start(ts: i64) -> Self;
    /// Records that steps `from..=to` were reached at `ts`.
    fn set(&mut self, from: usize, to: usize, ts: i64);
    fn write_steps(&self, reached: usize, out: &mut Vec<i64>);
}

/// Records nothing.
#[derive(Debug, Clone, Copy)]
struct NoPath;

impl PathStore for NoPath {
    fn start(_ts: i64) -> Self {
        Self
    }
    fn set(&mut self, _from: usize, _to: usize, _ts: i64) {}
    fn write_steps(&self, _reached: usize, out: &mut Vec<i64>) {
        out.clear();
    }
}

/// The timestamp at which each step was reached, sized to the smallest bucket
/// (`4`, `8`, `16`, or `32`) that fits `steps`.
#[derive(Debug, Clone, Copy)]
struct StepPath<const N: usize>([i64; N]);

impl<const N: usize> PathStore for StepPath<N> {
    fn start(ts: i64) -> Self {
        let mut path = [0; N];
        path[0] = ts;
        Self(path)
    }
    fn set(&mut self, from: usize, to: usize, ts: i64) {
        for step in &mut self.0[from..=to] {
            *step = ts;
        }
    }
    fn write_steps(&self, reached: usize, out: &mut Vec<i64>) {
        out.clear();
        out.extend_from_slice(&self.0[..reached]);
    }
}

/// One partial funnel chain: the timestamp of its entry event, and (with
/// [`StepPath`]) the timestamp at which each step `0..=level` was reached.
#[derive(Debug, Clone, Copy)]
struct Chain<P> {
    first: i64,
    path: P,
}

impl<P: PathStore> Chain<P> {
    /// A chain entered (step 0 reached) at `ts`.
    fn start(ts: i64) -> Self {
        Self {
            first: ts,
            path: P::start(ts),
        }
    }

    /// This chain extended through steps `from..=to`, all reached at `ts`.
    fn extended(mut self, from: usize, to: usize, ts: i64) -> Self {
        self.path.set(from, to, ts);
        self
    }
}

/// The chains known to have reached one funnel level.
///
/// Only the chain with the latest entry matters for future steps (a later
/// entry keeps every later event inside the window that an earlier entry
/// would), so one chain is kept per "age": `prev` among chains whose last
/// step is before the timestamp being processed, `cur` among chains that
/// reached this level at that timestamp. `strict_increase` may extend only
/// `prev`. Once a level is non-empty it stays non-empty, as in `ClickHouse`.
#[derive(Debug, Clone, Copy)]
struct Level<P> {
    prev: Option<Chain<P>>,
    cur: Option<Chain<P>>,
}

impl<P: PathStore> Level<P> {
    const EMPTY: Self = Self {
        prev: None,
        cur: None,
    };

    const fn is_set(&self) -> bool {
        self.prev.is_some() || self.cur.is_some()
    }

    /// The chain with the latest entry (`cur` on a tie: it was written last).
    fn best(&self) -> Option<Chain<P>> {
        match (self.prev, self.cur) {
            (Some(p), Some(c)) => Some(if c.first >= p.first { c } else { p }),
            (p, c) => c.or(p),
        }
    }

    fn offer(&mut self, chain: &Chain<P>) {
        if self.cur.is_none_or(|c| chain.first >= c.first) {
            self.cur = Some(*chain);
        }
    }

    /// Moves `cur` into `prev` when the timestamp advances.
    fn roll(&mut self) {
        if let Some(c) = self.cur.take()
            && self.prev.is_none_or(|p| c.first >= p.first)
        {
            self.prev = Some(c);
        }
    }
}

/// Signals that the scan must stop: the result is the highest level reached.
struct Stop;

/// Cached `extend_once` outcome shared by all non-candidate events of one step.
enum SharedExtend<P> {
    /// Not yet evaluated for this step.
    Uncomputed,
    /// Evaluated once; holds the resulting chain (if any).
    Computed(Option<Chain<P>>),
}

/// Mutable scan state shared by both per-timestamp-group evaluators.
struct Scan<P, const N: usize> {
    /// One entry per possible step in this bucket (`N` in `{4, 8, 16, 32}`);
    /// only the first `steps` are used (a fixed stack array: finalize runs
    /// once per group, so it avoids heap allocation and shrinks per-group
    /// stack zeroing for typical 1–4 step funnels).
    levels: [Level<P>; N],
    /// Bit `i` set when `levels[i].cur` may be set (rolled at the next group).
    dirty: u32,
    /// An entry (condition 1) event has been seen.
    first_event: bool,
    window: u64,
    steps: usize,
    /// Level count at which the scan may stop early: `max_possible` for
    /// count-only `window_funnel` (`NoPath`), or `steps` for
    /// `window_funnel_events` (`StepPath`, where a later chain reaching
    /// `max_possible < steps` must still replace earlier ties).
    stop_at: usize,
    mode: FunnelMode,
    /// `strict_increase`, or the `timestamp_dedup` extension mode, which
    /// skips a step at the timestamp of the step before it, i.e. the same.
    strict_increase: bool,
}

impl<P: PathStore, const N: usize> Scan<P, N> {
    /// `ts` is within the window opened at `first`. Events are sorted, so
    /// `ts >= first` and the gap, even spanning `DuckDB`'s ±infinity
    /// timestamps, fits in `u64`; `wrapping_sub` reinterpreted as `u64` is
    /// exactly that gap.
    const fn in_window(&self, ts: i64, first: i64) -> bool {
        ts.wrapping_sub(first).cast_unsigned() <= self.window
    }

    fn offer(&mut self, level: usize, chain: &Chain<P>) {
        self.levels[level].offer(chain);
        self.dirty |= 1 << level;
    }

    fn roll(&mut self) {
        let mut dirty = self.dirty;
        while dirty != 0 {
            let level = dirty.trailing_zeros() as usize;
            self.levels[level].roll();
            dirty &= dirty - 1;
        }
        self.dirty = 0;
    }

    /// Number of levels reached and the latest-entry chain at the highest.
    /// Levels are reached in order, so the set ones form a prefix.
    fn result(&self) -> (usize, Option<Chain<P>>) {
        let reached = self.levels[..self.steps]
            .iter()
            .take_while(|l| l.is_set())
            .count();
        let chain = reached
            .checked_sub(1)
            .and_then(|top| self.levels[top].best());
        (reached, chain)
    }

    /// The checks `ClickHouse` makes for an entry of condition `idx >= 1`
    /// before trying to extend a chain. `Ok(true)` means "try to extend",
    /// `Ok(false)` means "skip this entry".
    fn pre_extend(&self, idx: usize) -> Result<bool, Stop> {
        // strict_deduplication: a condition repeating a step already reached
        // stops the scan.
        if self.mode.has(FunnelMode::STRICT_DEDUPLICATION) && self.levels[idx].is_set() {
            return Err(Stop);
        }
        // strict_order: a step arriving before its predecessor stops the scan
        // (allow_reentry skips it instead).
        if self.mode.has(FunnelMode::STRICT_ORDER)
            && self.first_event
            && !self.levels[idx - 1].is_set()
        {
            return if self.mode.has(FunnelMode::ALLOW_REENTRY) {
                Ok(false)
            } else {
                Err(Stop)
            };
        }
        Ok(self.levels[idx - 1].is_set())
    }

    /// Handles the `strict_order` placeholder entries for rows matching no
    /// condition: they end the scan once a chain has been entered.
    fn no_condition_rows(&self, group: &[Event]) -> Result<(), Stop> {
        if self.mode.has(FunnelMode::STRICT_ORDER)
            && self.first_event
            && group.iter().any(|e| e.conditions == 0)
        {
            return Err(Stop);
        }
        Ok(())
    }

    /// Processes one timestamp group without `strict_once`: an event matching
    /// several conditions may fill several steps (`ClickHouse`'s
    /// `getEventLevelNonStrictOnce`).
    fn group_any(&mut self, group: &[Event], ts: i64) -> Result<(), Stop> {
        self.no_condition_rows(group)?;
        let present = group.iter().fold(0u32, |acc, e| acc | e.conditions);
        for idx in 0..self.steps {
            if present & (1 << idx) == 0 {
                continue;
            }
            if idx == 0 {
                self.offer(0, &Chain::start(ts));
                self.first_event = true;
                if self.stop_at == 1 {
                    return Err(Stop);
                }
                continue;
            }
            // Identical entries repeat the same effect, except that a second
            // one sees the level the first one set (strict_deduplication).
            let count = group.iter().filter(|e| e.condition(idx)).take(2).count();
            for _ in 0..count {
                if !self.pre_extend(idx)? {
                    continue;
                }
                let prev = &self.levels[idx - 1];
                // strict_increase extends only chains whose last step is
                // earlier than `ts`. (ClickHouse keeps a single chain per
                // level and can lose the valid earlier one here.)
                let source = if self.strict_increase {
                    prev.prev
                } else {
                    prev.best()
                };
                if let Some(chain) = source.filter(|c| self.in_window(ts, c.first)) {
                    self.offer(idx, &chain.extended(idx, idx, ts));
                    if idx + 1 == self.stop_at {
                        return Err(Stop);
                    }
                }
            }
        }
        Ok(())
    }

    /// Processes one timestamp group under `strict_once`: each event fills at
    /// most one step of a chain.
    ///
    /// `ClickHouse` enumerates every chain, which is exponential in the
    /// number of same-timestamp events matching several conditions (one
    /// 30-event group exceeded 6 GiB). Within one timestamp, whether a chain
    /// at level `idx - 1` that avoids event `u` exists reduces to whether the
    /// steps it spans can be given distinct events: a bipartite matching over
    /// at most 32 steps. Same-timestamp events are visited in
    /// `(timestamp, conditions)` order, so the answer does not depend on the
    /// order rows arrive in (`ClickHouse`'s does).
    fn group_once(&mut self, group: &[Event], ts: i64, matcher: &mut Matcher) -> Result<(), Stop> {
        self.no_condition_rows(group)?;
        matcher.reset(group, self.steps);
        if group.len() < 2 {
            return self.group_once_single(group, ts, matcher);
        }

        let limit = self.steps + 1;
        let max_non_cand: u8 = if self.mode.has(FunnelMode::STRICT_DEDUPLICATION) {
            2
        } else {
            1
        };

        'step: for idx in 0..self.steps {
            if idx == 0 {
                if !matcher.candidates[0].is_empty() {
                    self.offer(0, &Chain::start(ts));
                    self.first_event = true;
                    if self.stop_at == 1 {
                        return Err(Stop);
                    }
                }
                continue;
            }
            let cand_len = matcher.candidates[idx].len();
            if cand_len == 0 {
                continue;
            }
            for ci in 0..cand_len {
                let u = matcher.candidates[idx][ci];
                if !self.pre_extend(idx)? {
                    continue 'step;
                }
                if let Some(chain) = self.extend_once(matcher, group, idx, u, ts) {
                    self.offer(idx, &chain);
                    if idx + 1 == self.stop_at {
                        return Err(Stop);
                    }
                }
            }
            if cand_len < limit {
                continue;
            }

            // Events after `candidates[idx]` may interleave kept candidates of
            // other steps with spans of non-candidates. At most `max_non_cand`
            // matching non-candidates need to run per span; every later kept
            // candidate still runs in index order to preserve `StepPath` ties.
            let after = matcher.candidates[idx][cand_len - 1] + 1;
            let mut shared = SharedExtend::Uncomputed;
            let mut span_start = after;
            let kept_start = matcher.kept_candidates.partition_point(|&v| v < after);
            let kept_len = matcher.kept_candidates.len();

            for ki in kept_start..kept_len {
                let v = matcher.kept_candidates[ki];
                if !group[v].condition(idx) {
                    continue;
                }
                if !self.apply_non_candidate_span(
                    matcher,
                    group,
                    idx,
                    span_start..v,
                    ts,
                    max_non_cand,
                    &mut shared,
                )? {
                    continue 'step;
                }
                if !self.pre_extend(idx)? {
                    continue 'step;
                }
                if let Some(chain) = self.extend_once(matcher, group, idx, v, ts) {
                    self.offer(idx, &chain);
                    if idx + 1 == self.stop_at {
                        return Err(Stop);
                    }
                }
                span_start = v + 1;
            }
            let _ = self.apply_non_candidate_span(
                matcher,
                group,
                idx,
                span_start..group.len(),
                ts,
                max_non_cand,
                &mut shared,
            )?;
        }
        Ok(())
    }

    /// Fast path of [`Self::group_once`] for a one-event timestamp group.
    fn group_once_single(
        &mut self,
        group: &[Event],
        ts: i64,
        matcher: &mut Matcher,
    ) -> Result<(), Stop> {
        let event = group[0];
        for idx in 0..self.steps {
            if !event.condition(idx) {
                continue;
            }
            if idx == 0 {
                self.offer(0, &Chain::start(ts));
                self.first_event = true;
                if self.stop_at == 1 {
                    return Err(Stop);
                }
                continue;
            }
            if !self.pre_extend(idx)? {
                continue;
            }
            if let Some(chain) = self.extend_once(matcher, group, idx, 0, ts) {
                self.offer(idx, &chain);
                if idx + 1 == self.stop_at {
                    return Err(Stop);
                }
            }
        }
        Ok(())
    }

    /// Processes up to `max_non_cand` matching non-candidate events in `span`
    /// for step `idx`. Returns `Ok(false)` when `pre_extend` indicates no
    /// further event of step `idx` can advance.
    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper factoring non-candidate span logic out of group_once"
    )]
    fn apply_non_candidate_span(
        &mut self,
        matcher: &mut Matcher,
        group: &[Event],
        idx: usize,
        span: std::ops::Range<usize>,
        ts: i64,
        max_non_cand: u8,
        shared: &mut SharedExtend<P>,
    ) -> Result<bool, Stop> {
        let mut budget = max_non_cand;
        for u in span {
            if !group[u].condition(idx) {
                continue;
            }
            if !self.pre_extend(idx)? {
                return Ok(false);
            }
            let extended = match *shared {
                SharedExtend::Computed(chain) => chain,
                SharedExtend::Uncomputed => {
                    let chain = self.extend_once(matcher, group, idx, u, ts);
                    *shared = SharedExtend::Computed(chain);
                    chain
                }
            };
            if let Some(chain) = extended {
                self.offer(idx, &chain);
                if idx + 1 == self.stop_at {
                    return Err(Stop);
                }
            }
            budget -= 1;
            if budget == 0 {
                break;
            }
        }
        Ok(true)
    }

    /// The latest-entry chain that event `u` (matching condition `idx`) can
    /// extend under `strict_once`, if any.
    ///
    /// Candidate bases: a chain entered in this group (entry at `ts`, steps
    /// `0..idx` filled by distinct events of the group other than `u`), or
    /// a chain from an earlier timestamp at level `j` extended through steps
    /// `j + 1..idx` by distinct events of the group other than `u`. Under
    /// `strict_increase` no step may be filled at the same timestamp as the
    /// one before it, so only a chain at level `idx - 1` from an earlier
    /// timestamp qualifies.
    fn extend_once(
        &self,
        matcher: &mut Matcher,
        group: &[Event],
        idx: usize,
        u: usize,
        ts: i64,
    ) -> Option<Chain<P>> {
        if !self.strict_increase && matcher.distinct_events_exist(group, 0, idx, u) {
            return Some(Chain::start(ts).extended(0, idx, ts));
        }
        let lowest = if self.strict_increase { idx - 1 } else { 0 };
        let mut best: Option<(usize, Chain<P>)> = None;
        for j in lowest..idx {
            let Some(base) = self.levels[j].prev else {
                continue;
            };
            if !self.in_window(ts, base.first) || best.is_some_and(|(_, b)| b.first >= base.first) {
                continue;
            }
            if matcher.distinct_events_exist(group, j + 1, idx, u) {
                best = Some((j, base));
            }
        }
        best.map(|(j, base)| base.extended(j + 1, idx, ts))
    }
}

/// Answers "can steps `lo..hi` each get a distinct event of this
/// same-timestamp group, none of them event `exclude`?" for `strict_once`.
///
/// Each step keeps at most `steps + 1` candidate events: a step needs one
/// event, the other steps use at most `steps - 1` and one more may be
/// excluded, so a step with that many candidates can always be served and
/// extra candidates never change an answer. Answers are cached per step
/// range and per the excluded event's conditions inside that range: events
/// with equal conditions there are interchangeable (swapping them is a graph
/// isomorphism), so excluding either gives one answer, however many such
/// events the group holds. This bounds the work and scratch memory for a
/// large group by `O(steps²)` (`<= 32 × 33 = 1,056` kept candidates) rather
/// than the group size; keying on the event's index instead made 31
/// overlapping conditions over 32 simultaneous events 60 times slower than
/// the other modes.
///
/// Reuses all scratch allocations across timestamp groups within one
/// `finalize()` call via [`Self::reset`].
struct Matcher {
    /// Number of events in the group.
    group_len: usize,
    candidates: Vec<Vec<usize>>,
    /// Sorted, deduplicated indices of all kept candidates across `0..steps`
    /// (at most `steps * (steps + 1) <= 1,056` entries, `O(steps²)` memory).
    kept_candidates: Vec<usize>,
    cache: std::collections::HashMap<u64, bool, BuildPackedKeyHasher>,
    /// Reusable Kuhn augmenting-path scratch buffers.
    owner: Vec<(usize, usize)>,
    seen: Vec<usize>,
}

impl Matcher {
    fn empty() -> Self {
        Self {
            group_len: 0,
            candidates: Vec::new(),
            kept_candidates: Vec::new(),
            cache: std::collections::HashMap::default(),
            owner: Vec::new(),
            seen: Vec::new(),
        }
    }

    #[cfg(test)]
    fn new(group: &[Event], steps: usize) -> Self {
        let mut matcher = Self::empty();
        matcher.reset(group, steps);
        matcher
    }

    fn reset(&mut self, group: &[Event], steps: usize) {
        self.group_len = group.len();
        // A one-event group never needs a matching (see
        // `distinct_events_exist`), so it skips building the candidates.
        if group.len() < 2 {
            self.kept_candidates.clear();
            return;
        }
        if self.candidates.len() < steps {
            self.candidates.resize_with(steps, Vec::new);
        }
        for cand in self.candidates.iter_mut().take(steps) {
            cand.clear();
        }
        let limit = steps + 1;
        // Single pass over `group`: track which steps still need candidates
        // and stop immediately once every step has reached `limit`.
        let mut active_steps: u32 = if steps >= MAX_STEPS {
            u32::MAX
        } else {
            (1u32 << steps) - 1
        };
        for (e, event) in group.iter().enumerate() {
            let mut relevant = event.conditions & active_steps;
            while relevant != 0 {
                let step = relevant.trailing_zeros() as usize;
                relevant &= relevant - 1;
                let cand = &mut self.candidates[step];
                cand.push(e);
                if cand.len() == limit {
                    active_steps &= !(1u32 << step);
                }
            }
            if active_steps == 0 {
                break;
            }
        }
        self.kept_candidates.clear();
        for events in self.candidates.iter().take(steps) {
            self.kept_candidates.extend_from_slice(events);
        }
        self.kept_candidates.sort_unstable();
        self.kept_candidates.dedup();
        self.cache.clear();
    }

    /// Whether event `e` is a kept candidate of some step. Events that are
    /// not cannot change any answer when excluded. (In a one-event group the
    /// candidates are not built; that event counts as a candidate.)
    #[cfg(test)]
    fn is_candidate(&self, e: usize) -> bool {
        self.group_len < 2 || self.kept_candidates.binary_search(&e).is_ok()
    }

    /// `exclude` is an event of `group` (the one extending the chain).
    fn distinct_events_exist(
        &mut self,
        group: &[Event],
        lo: usize,
        hi: usize,
        exclude: usize,
    ) -> bool {
        if lo >= hi {
            return true;
        }
        // The other events of the group are all there is to give out.
        if hi - lo > self.group_len - 1 {
            return false;
        }
        if hi - lo == 1 {
            return self.candidates[lo].iter().any(|&e| e != exclude);
        }
        let range = (u64::MAX << lo) & !(u64::MAX << hi);
        // lo, hi <= 32 fit in 6 bits each; the excluded event's conditions
        // inside the range (at most 32 bits) fill the rest.
        let restricted = u64::from(group[exclude].conditions) & range;
        let key = lo as u64 | (hi as u64) << 6 | restricted << 12;
        if let Some(&known) = self.cache.get(&key) {
            return known;
        }
        let answer = Self::matching_exists(
            &self.candidates[lo..hi],
            exclude,
            &mut self.owner,
            &mut self.seen,
        );
        if self.cache.try_reserve(1).is_err() {
            return answer;
        }
        self.cache.insert(key, answer);
        answer
    }

    /// Kuhn's augmenting-path bipartite matching of steps to events.
    fn matching_exists(
        candidates: &[Vec<usize>],
        exclude: usize,
        owner: &mut Vec<(usize, usize)>,
        seen: &mut Vec<usize>,
    ) -> bool {
        fn augment(
            step: usize,
            candidates: &[Vec<usize>],
            exclude: usize,
            owner: &mut Vec<(usize, usize)>,
            seen: &mut Vec<usize>,
        ) -> bool {
            for &event in &candidates[step] {
                if event == exclude || seen.contains(&event) {
                    continue;
                }
                seen.push(event);
                match owner.iter().position(|&(e, _)| e == event) {
                    None => {
                        owner.push((event, step));
                        return true;
                    }
                    Some(pos) => {
                        let other = owner[pos].1;
                        if augment(other, candidates, exclude, owner, seen) {
                            // `other` now owns a different event; give this one to `step`.
                            owner[pos] = (event, step);
                            return true;
                        }
                    }
                }
            }
            false
        }

        owner.clear();
        (0..candidates.len()).all(|step| {
            seen.clear();
            augment(step, candidates, exclude, owner, seen)
        })
    }
}

/// A hasher for [`Matcher`]'s packed `u64` keys: one multiply (Fibonacci
/// hashing). The keys are small integers, so `SipHash`'s protection against
/// adversarial keys buys nothing here, and it was most of `strict_once`'s
/// time.
#[derive(Default)]
struct PackedKeyHasher(u64);

impl std::hash::Hasher for PackedKeyHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    fn write_u64(&mut self, x: u64) {
        self.0 = x.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

type BuildPackedKeyHasher = std::hash::BuildHasherDefault<PackedKeyHasher>;

/// State for the `window_funnel` aggregate function.
///
/// Collects timestamped events during `update`, then evaluates the funnel in
/// `finalize`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WindowFunnelState {
    /// Collected events (timestamp + conditions bitmask). Sorted in
    /// finalize. The first two live inline: with millions of tiny groups, a
    /// heap allocation per group (freed on another thread) dominated the cost.
    pub events: smallvec::SmallVec<[Event; 2]>,
    /// Window size in microseconds.
    pub window_size_us: i64,
    /// Number of funnel steps (conditions).
    pub num_conditions: usize,
    /// Bitwise OR of all event condition masks stored through `update` / FFI.
    /// Packs into the trailing 4-byte padding of `WindowFunnelState` (0 extra
    /// bytes; `FfiState` stays 72 B) and enables O(1) finalize short-circuits
    /// when condition 1 (or condition 2 for count-only `window_funnel`) never
    /// fired in the group.
    pub(crate) seen_conditions: u32,
    /// Funnel mode (combinable bitmask).
    pub mode: FunnelMode,
    /// Whether `window_size_us` came from a row (a zero window is valid, so
    /// zero cannot mean "unset").
    pub window_set: bool,
    /// Whether `mode` came from a row's non-`NULL` mode argument.
    pub mode_set: bool,
    /// Unit of timestamps stored in [`events`](Self::events) (`Micros` for
    /// `TIMESTAMP`/`TIMESTAMPTZ`, `Nanos` for `TIMESTAMP_NS`/`TIMESTAMPTZ_NS`).
    pub timestamp_unit: TimestampUnit,
}

impl WindowFunnelState {
    /// Creates a new empty state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            events: smallvec::SmallVec::new_const(),
            window_size_us: 0,
            num_conditions: 0,
            seen_conditions: 0,
            mode: FunnelMode::DEFAULT,
            window_set: false,
            mode_set: false,
            timestamp_unit: TimestampUnit::Micros,
        }
    }

    /// Whether an event with no true condition must still be stored.
    ///
    /// Such an event cannot fill a funnel step, so it is dropped to save
    /// memory, except under `strict_order`, where it interrupts the chain (as
    /// in `ClickHouse`). `mode_may_change` is for a caller that has not read
    /// the group's mode yet (a `NULL` mode argument so far): the mode may still
    /// turn out to be `strict_order`, so the event is kept and finalize ignores
    /// it in the other modes. The FFI update and [`update`](Self::update) share
    /// this one rule.
    #[must_use]
    pub fn keeps_conditionless_events(&self, mode_may_change: bool) -> bool {
        self.mode.has(FunnelMode::STRICT_ORDER) || mode_may_change
    }

    /// Adds an event to the state.
    ///
    /// Events where no condition is true are dropped unless
    /// [`keeps_conditionless_events`](Self::keeps_conditionless_events) says
    /// otherwise. The mode must be set before the event is added.
    ///
    /// `num_conditions` is the total number of funnel steps. This is passed
    /// explicitly because the `Event` bitmask does not carry length information.
    pub fn update(&mut self, event: Event, num_conditions: usize) {
        self.num_conditions = num_conditions;
        if event.has_any_condition() || self.keeps_conditionless_events(false) {
            self.seen_conditions |= event.conditions;
            self.events.push(event);
        }
    }

    /// Combines two states by concatenating their event lists, returning a new state.
    ///
    /// Events do not need to be in sorted order during combine because
    /// `finalize()` sorts them before scanning.
    #[must_use]
    pub fn combine(&self, other: &Self) -> Self {
        let mut combined = self.clone();
        combined.combine_in_place(other);
        combined
    }

    /// Combines another state into `self` in-place by appending its events.
    ///
    /// This is the preferred combine method for sequential (left-fold) chains.
    /// By extending `self.events` in-place, Vec's doubling growth strategy
    /// provides O(N) amortized total copies for a chain of N single-event
    /// combines, compared to O(N²) when allocating a new Vec per combine.
    pub fn combine_in_place(&mut self, other: &Self) {
        if !other.events.is_empty() {
            self.events.extend_from_slice(&other.events);
        }
        self.seen_conditions |= other.seen_conditions;
        self.num_conditions = self.num_conditions.max(other.num_conditions);
        // Propagate window_size and mode from whichever state has them set.
        // DuckDB's segment tree creates fresh (zero-initialized) target states
        // and combines source states into them, so these fields must be
        // propagated. (The FFI layer rejects groups whose rows disagree.)
        if !self.window_set && (other.window_set || self.window_size_us == 0) {
            self.window_size_us = other.window_size_us;
            self.window_set = other.window_set;
        }
        if !self.mode_set && (other.mode_set || self.mode.is_default()) {
            self.mode = other.mode;
            self.mode_set = other.mode_set;
        }
        self.timestamp_unit = self.timestamp_unit.combine(other.timestamp_unit);
    }

    /// Computes the number of funnel steps reached (0..=`num_conditions`).
    #[must_use]
    pub fn finalize(&mut self) -> i64 {
        self.finalize_inner(false)
    }

    /// FFI finalize fast path trusting `seen_conditions` (maintained on every
    /// FFI push and combine) to skip sorting and scanning impossible/1-step
    /// groups in O(1).
    #[inline]
    pub(crate) fn finalize_ffi(&mut self) -> i64 {
        self.finalize_inner(true)
    }

    fn finalize_inner(&mut self, trust_seen: bool) -> i64 {
        let steps = self.num_conditions.min(MAX_STEPS);
        if self.events.is_empty() || steps == 0 {
            return 0;
        }
        let seen = if trust_seen {
            self.seen_conditions
        } else {
            self.events.iter().fold(0u32, |acc, e| acc | e.conditions)
        };
        let max_possible = ((!seen).trailing_zeros() as usize).min(steps);
        // `max_possible == 0`: condition 1 never fired → 0 across all modes.
        // `max_possible == 1`: condition 1 fired at least once and condition 2
        // never fired (or `steps == 1`) → scan is guaranteed to reach level 1
        // and cannot reach level 2 across all 24 mode combinations (no mode
        // stops before `first_event` becomes true).
        if max_possible <= 1 {
            return i64::try_from(max_possible).unwrap_or(0);
        }
        let reached = match steps {
            1..=4 => self.evaluate::<NoPath, 4>(max_possible).0,
            5..=8 => self.evaluate::<NoPath, 8>(max_possible).0,
            9..=16 => self.evaluate::<NoPath, 16>(max_possible).0,
            _ => self.evaluate::<NoPath, MAX_STEPS>(max_possible).0,
        };
        i64::try_from(reached).unwrap_or(0)
    }

    /// Writes the winning chain's step timestamps into `out` (reusing its
    /// capacity across groups in the FFI finalize loop).
    pub(crate) fn finalize_events_into(&mut self, out: &mut Vec<i64>, trust_seen: bool) {
        out.clear();
        let steps = self.num_conditions.min(MAX_STEPS);
        if self.events.is_empty() || steps == 0 {
            return;
        }
        let seen = if trust_seen {
            self.seen_conditions
        } else {
            self.events.iter().fold(0u32, |acc, e| acc | e.conditions)
        };
        let max_possible = ((!seen).trailing_zeros() as usize).min(steps);
        if max_possible == 0 {
            return;
        }
        if max_possible == 1 && self.events.len() == 1 {
            out.push(self.events[0].timestamp_us);
            return;
        }
        match steps {
            1..=4 => self.evaluate_events_into::<4>(out, steps),
            5..=8 => self.evaluate_events_into::<8>(out, steps),
            9..=16 => self.evaluate_events_into::<16>(out, steps),
            _ => self.evaluate_events_into::<MAX_STEPS>(out, steps),
        }
    }

    /// Computes the step timestamps of the chain that reached the most steps.
    ///
    /// Returns one timestamp per step reached, so the length always equals
    /// [`finalize`](Self::finalize)'s result. When the funnel completes, the
    /// scan stops at the first event that completes it, and of the chains
    /// that event completes, the one with the latest entry is returned.
    /// Otherwise, among chains reaching the most steps, the one with the
    /// latest entry is returned (on a tie, the one completed last). An event that fills
    /// several steps contributes its timestamp once per step. Empty when no
    /// entry condition matches.
    #[must_use]
    pub fn finalize_events(&mut self) -> Vec<i64> {
        let mut out = Vec::new();
        self.finalize_events_into(&mut out, false);
        out
    }

    fn evaluate_events_into<const N: usize>(&mut self, out: &mut Vec<i64>, steps: usize) {
        if let (reached, Some(chain)) = self.evaluate::<StepPath<N>, N>(steps) {
            chain.path.write_steps(reached, out);
        }
    }

    /// Runs `ClickHouse`'s `windowFunnel` scan over the sorted events.
    ///
    /// Each event contributes one entry per true condition (plus, under
    /// `strict_order`, one placeholder when none is true), visited in
    /// `(timestamp, condition)` order. For each level the latest-entry chain
    /// is tracked; an entry for condition `k` extends the chain at level
    /// `k - 1` when it is within the window of that chain's entry. Mode
    /// checks may stop the scan early. The result is the number of levels
    /// reached.
    ///
    /// Time: O(n log n) for the sort, then O(n * k) for the scan, plus a
    /// bounded matching per same-timestamp entry under `strict_once`.
    fn evaluate<P: PathStore, const N: usize>(
        &mut self,
        stop_at: usize,
    ) -> (usize, Option<Chain<P>>) {
        let steps = self.num_conditions.min(MAX_STEPS);
        if self.events.is_empty() || steps == 0 {
            return (0, None);
        }
        sort_events(&mut self.events);

        let mode = self.mode;
        // The SQL layer rejects negative windows; direct Rust callers setting a
        // negative `window_size_us` clamp safely to 0 instead of wrapping to
        // `u64::MAX` (CORR-4).
        let mut scan = Scan::<P, N> {
            levels: [Level::EMPTY; N],
            dirty: 0,
            first_event: false,
            window: self.timestamp_unit.micros_to_ticks_u64(self.window_size_us),
            steps,
            stop_at,
            mode,
            strict_increase: mode.has(FunnelMode::STRICT_INCREASE)
                || mode.has(FunnelMode::TIMESTAMP_DEDUP),
        };
        let mut matcher = Matcher::empty();

        for group in self
            .events
            .chunk_by(|a, b| a.timestamp_us == b.timestamp_us)
        {
            let ts = group[0].timestamp_us;
            scan.roll();
            let outcome = if mode.has(FunnelMode::STRICT_ONCE) {
                scan.group_once(group, ts, &mut matcher)
            } else {
                scan.group_any(group, ts)
            };
            if outcome.is_err() {
                break;
            }
        }
        scan.result()
    }
}

impl Default for WindowFunnelState {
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
        let mut state = WindowFunnelState::new();
        assert_eq!(state.finalize(), 0);
    }

    #[test]
    fn test_complete_funnel() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000; // 1 hour
        state.update(make_event(0, &[true, false, false]), 3); // step 0
        state.update(make_event(1_000_000, &[false, true, false]), 3); // step 1
        state.update(make_event(2_000_000, &[false, false, true]), 3); // step 2
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_partial_funnel() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.update(make_event(0, &[true, false, false]), 3); // step 0
        state.update(make_event(1_000_000, &[false, true, false]), 3); // step 1
        // No step 2
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_window_expiry() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 60_000_000; // 1 minute
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(30_000_000, &[false, true, false]), 3); // 30s, within window
        state.update(make_event(120_000_000, &[false, false, true]), 3); // 120s, outside window
        assert_eq!(state.finalize(), 2); // Only reached step 1
    }

    #[test]
    fn test_no_entry_point() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.update(make_event(0, &[false, true, false]), 3); // No step 0
        state.update(make_event(1_000_000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 0);
    }

    #[test]
    fn test_multiple_entries_best_wins() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 60_000_000; // 1 minute
        // First entry: step 0, then window expires before step 1
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(120_000_000, &[false, true, false]), 3); // too late
        // Second entry: step 0, step 1 within window
        state.update(make_event(200_000_000, &[true, false, false]), 3);
        state.update(make_event(230_000_000, &[false, true, false]), 3); // 30s, ok
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_single_step_funnel() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.update(make_event(0, &[true]), 1);
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_no_matching_events() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.num_conditions = 3;
        state.update(make_event(0, &[false, false, false]), 3);
        assert_eq!(state.finalize(), 0);
    }

    #[test]
    fn test_nanos_submicrosecond_strict_increase_and_window_boundary() {
        // 1 ns vs 400 ns under strict_increase must reach step 2 (not collapse to 1).
        let mut state = WindowFunnelState::new();
        state.timestamp_unit = TimestampUnit::Nanos;
        state.window_size_us = 1; // 1_000 ns
        state.window_set = true;
        state.mode = FunnelMode::STRICT_INCREASE;
        state.mode_set = true;
        state.update(make_event(1, &[true, false]), 2);
        state.update(make_event(400, &[false, true]), 2);
        assert_eq!(state.finalize(), 2);
        assert_eq!(state.finalize_events(), vec![1, 400]);

        // Exact same nanosecond fails strict_increase.
        let mut tie = WindowFunnelState::new();
        tie.timestamp_unit = TimestampUnit::Nanos;
        tie.window_size_us = 1;
        tie.mode = FunnelMode::STRICT_INCREASE;
        tie.update(make_event(400, &[true, false]), 2);
        tie.update(make_event(400, &[false, true]), 2);
        assert_eq!(tie.finalize(), 1);
        assert_eq!(tie.finalize_events(), vec![400]);

        // Exact window boundary: 1_000 ns inclusive, 1_001 ns expired.
        let mut boundary = WindowFunnelState::new();
        boundary.timestamp_unit = TimestampUnit::Nanos;
        boundary.window_size_us = 1; // 1_000 ns
        boundary.update(make_event(1, &[true, false]), 2);
        boundary.update(make_event(1_001, &[false, true]), 2);
        assert_eq!(boundary.finalize(), 2);

        let mut expired = WindowFunnelState::new();
        expired.timestamp_unit = TimestampUnit::Nanos;
        expired.window_size_us = 1; // 1_000 ns
        expired.update(make_event(1, &[true, false]), 2);
        expired.update(make_event(1_002, &[false, true]), 2);
        assert_eq!(expired.finalize(), 1);
    }

    #[test]
    fn test_nanos_large_window_and_combine_into_fresh_target() {
        use crate::common::timestamp::MICROS_PER_DAY;

        // 300-year window (> i64::MAX ns, fits in u64 ns) across signed epoch
        // boundary propagated into a fresh target.
        let mut source = WindowFunnelState::new();
        source.timestamp_unit = TimestampUnit::Nanos;
        source.window_size_us = 109_500 * MICROS_PER_DAY;
        source.window_set = true;
        source.update(make_event(-4_000_000_000_000_000_000, &[true, false]), 2);
        source.update(make_event(4_000_000_000_000_000_000, &[false, true]), 2);

        let mut fresh = WindowFunnelState::new();
        fresh.combine_in_place(&source);
        assert_eq!(fresh.timestamp_unit, TimestampUnit::Nanos);
        assert_eq!(fresh.finalize(), 2);

        // 1_000_000-day window (> u64::MAX ns): saturates cleanly across full i64 span.
        let mut huge = WindowFunnelState::new();
        huge.timestamp_unit = TimestampUnit::Nanos;
        huge.window_size_us = 1_000_000 * MICROS_PER_DAY;
        huge.update(make_event(i64::MIN, &[true, false]), 2);
        huge.update(make_event(i64::MAX, &[false, true]), 2);
        assert_eq!(huge.finalize(), 2);
    }

    #[test]
    fn test_all_conditions_same_row() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        // One event satisfying every condition fills every step (one entry
        // per true condition, as in ClickHouse; verified against
        // windowFunnel(3600) on ClickHouse 26.9.8.3, which returns 3).
        state.update(make_event(0, &[true, true, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_strict_mode() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_DEDUPLICATION;
        state.update(make_event(0, &[true, false, false]), 3); // step 0
        state.update(make_event(1_000, &[true, false, false]), 3); // step 0 again!
        state.update(make_event(2_000, &[false, true, false]), 3); // step 1
        // In strict mode, step 0 fired again before step 1,
        // so the first entry's chain breaks at step 0.
        // But the second entry at t=1000 can match step 1 at t=2000.
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_combine() {
        let mut a = WindowFunnelState::new();
        a.window_size_us = 3_600_000_000;
        a.update(make_event(0, &[true, false]), 2);

        let mut b = WindowFunnelState::new();
        b.window_size_us = 3_600_000_000;
        b.update(make_event(1_000_000, &[false, true]), 2);

        let mut combined = a.combine(&b);
        assert_eq!(combined.finalize(), 2);
    }

    #[test]
    fn test_events_unsorted_input() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        // Insert out of order — finalize should sort
        state.update(make_event(2_000_000, &[false, false, true]), 3);
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1_000_000, &[false, true, false]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_large_funnel() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000; // 1 hour
        let n = 8; // Test with 8 conditions
        for i in 0..n {
            let mut conds = vec![false; n];
            conds[i] = true;
            state.update(make_event(i64::try_from(i).unwrap() * 1_000_000, &conds), n);
        }
        assert_eq!(state.finalize(), i64::try_from(n).unwrap());
    }

    // --- StrictOrder mode tests ---

    #[test]
    fn test_strict_order_basic_success() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_ORDER;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1_000, &[false, true, false]), 3);
        state.update(make_event(2_000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_strict_order_earlier_condition_breaks_chain() {
        // In StrictOrder, if any earlier condition fires between matched steps,
        // the chain breaks.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_ORDER;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1_000, &[true, false, false]), 3); // cond[0] fires again
        state.update(make_event(2_000, &[false, true, false]), 3);
        // The entry at t=0 is broken by the entry condition firing again at
        // t=1000 (it reaches step 1); the entry at t=1000 then reaches step 2.
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_strict_order_unrelated_event_breaks_chain() {
        // Under strict_order an event matching no condition interrupts the
        // chain ("doesn't allow interventions of other events"). ClickHouse
        // 26.9.8.3 windowFunnel(3600, 'strict_order') returns 1 here.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_ORDER;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1_000, &[false, false, false]), 3);
        state.update(make_event(2_000, &[false, true, false]), 3);
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_strict_order_empty() {
        let mut state = WindowFunnelState::new();
        state.mode = FunnelMode::STRICT_ORDER;
        assert_eq!(state.finalize(), 0);
    }

    // --- StrictDeduplication mode tests ---

    #[test]
    fn test_strict_dedup_basic_success() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::TIMESTAMP_DEDUP;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1_000, &[false, true, false]), 3);
        state.update(make_event(2_000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_strict_dedup_skips_same_timestamp() {
        // Events with identical timestamps for the next condition are skipped
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::TIMESTAMP_DEDUP;
        state.update(make_event(0, &[true, false]), 2); // step 0, prev_ts = 0
        state.update(make_event(0, &[false, true]), 2); // same ts=0, skipped
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_strict_dedup_different_timestamps_ok() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::TIMESTAMP_DEDUP;
        state.update(make_event(0, &[true, false]), 2);
        state.update(make_event(1, &[false, true]), 2); // different ts
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_strict_dedup_skips_then_matches_later() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::TIMESTAMP_DEDUP;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(0, &[false, true, false]), 3); // same ts, skipped
        state.update(make_event(1_000, &[false, true, false]), 3); // different ts, matches
        state.update(make_event(2_000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_strict_dedup_empty() {
        let mut state = WindowFunnelState::new();
        state.mode = FunnelMode::TIMESTAMP_DEDUP;
        assert_eq!(state.finalize(), 0);
    }

    // --- Additional edge cases ---

    #[test]
    fn test_default_mode_is_default() {
        let state = WindowFunnelState::new();
        assert_eq!(state.mode, FunnelMode::DEFAULT);
    }

    #[test]
    fn test_zero_window_size_same_timestamp() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 0;
        state.update(make_event(0, &[true, false]), 2);
        state.update(make_event(0, &[false, true]), 2); // 0 - 0 = 0, not > 0, within window
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_zero_window_any_gap_breaks() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 0;
        state.update(make_event(0, &[true, false]), 2);
        state.update(make_event(1, &[false, true]), 2); // 1us > 0
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_combine_empty_states() {
        let a = WindowFunnelState::new();
        let b = WindowFunnelState::new();
        let mut combined = a.combine(&b);
        assert_eq!(combined.finalize(), 0);
    }

    #[test]
    fn test_combine_preserves_mode() {
        let mut a = WindowFunnelState::new();
        a.mode = FunnelMode::STRICT_DEDUPLICATION;
        a.window_size_us = 3_600_000_000;

        let b = WindowFunnelState::new();
        let combined = a.combine(&b);
        assert_eq!(combined.mode, FunnelMode::STRICT_DEDUPLICATION);
    }

    #[test]
    fn test_strict_mode_allows_forward_movement() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_DEDUPLICATION;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1_000, &[false, true, false]), 3);
        state.update(make_event(2_000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_strict_mode_backward_step_breaks() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_DEDUPLICATION;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1_000, &[false, true, false]), 3); // step 1
        state.update(make_event(2_000, &[false, true, false]), 3); // step 1 fires again
        state.update(make_event(3_000, &[false, false, true]), 3); // step 2
        // The repeat at t=2000 hits a level that was already reached, which
        // stops the scan under strict_deduplication, so step 3 is never seen.
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_duplicate_timestamps_default_mode() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        // Multiple events at the same timestamp in default mode
        state.update(make_event(100, &[true, false]), 2);
        state.update(make_event(100, &[false, true]), 2);
        assert_eq!(state.finalize(), 2);
    }

    // --- Mutation testing coverage: combine_in_place ---

    #[test]
    fn test_combine_in_place_basic() {
        let mut a = WindowFunnelState::new();
        a.window_size_us = 3_600_000_000;
        a.update(make_event(0, &[true, false]), 2);

        let mut b = WindowFunnelState::new();
        b.window_size_us = 3_600_000_000;
        b.update(make_event(1_000_000, &[false, true]), 2);

        a.combine_in_place(&b);
        assert_eq!(a.events.len(), 2);
        assert_eq!(a.finalize(), 2);
    }

    #[test]
    fn test_combine_in_place_empty_other() {
        let mut a = WindowFunnelState::new();
        a.window_size_us = 3_600_000_000;
        a.update(make_event(0, &[true, false]), 2);

        let b = WindowFunnelState::new();
        a.combine_in_place(&b);
        assert_eq!(a.events.len(), 1);
    }

    // --- finalize edge cases ---

    #[test]
    fn test_finalize_events_but_zero_conditions() {
        // Events but zero funnel steps: there is no step to reach.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        // Manually push an event without going through update (which sets num_conditions)
        state.events.push(Event::new(0, 1));
        state.num_conditions = 0;
        assert_eq!(state.finalize(), 0);
    }

    #[test]
    fn test_finalize_no_events_with_conditions() {
        // Funnel steps but no events: nothing to reach.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.num_conditions = 3;
        assert_eq!(state.finalize(), 0);
    }

    // --- Window and boundary edge cases ---

    #[test]
    fn test_window_boundary_exactly_at_limit_included() {
        // An event exactly window_size_us after the entry is inside the window.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 1000;
        state.update(make_event(0, &[true, false]), 2);
        state.update(make_event(1000, &[false, true]), 2); // exactly at boundary
        // 1000 - 0 = 1000, which is NOT > 1000, so included
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_window_boundary_one_past_excluded() {
        // Complement of above: one microsecond past the boundary is excluded.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 1000;
        state.update(make_event(0, &[true, false]), 2);
        state.update(make_event(1001, &[false, true]), 2); // one past boundary
        // 1001 - 0 = 1001 > 1000, so excluded
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_strict_dedup_timestamp_equality_not_inequality() {
        // Under timestamp_dedup an event at the previous event's timestamp
        // cannot extend a chain; one at a later timestamp can.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::TIMESTAMP_DEDUP;
        state.update(make_event(100, &[true, false]), 2); // step 0, prev_ts=100
        state.update(make_event(100, &[false, true]), 2); // same ts → SKIP
        state.update(make_event(101, &[false, true]), 2); // different ts → match
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_combine_in_place_num_conditions_max() {
        // Kills mutant: remove .max() in combine_in_place num_conditions update.
        let mut a = WindowFunnelState::new();
        a.window_size_us = 3_600_000_000;
        a.update(make_event(0, &[true, false, false]), 3);

        let mut b = WindowFunnelState::new();
        b.window_size_us = 3_600_000_000;
        b.update(make_event(1_000, &[false, true, false, false, false]), 5);

        a.combine_in_place(&b);
        // num_conditions should be max(3, 5) = 5, not 3
        assert_eq!(a.num_conditions, 5);
    }

    #[test]
    fn test_later_entry_completes_after_earlier_chain_expires() {
        // The first entry reaches step 2 and its third step falls outside
        // the window; a second entry completes all three steps.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 60_000_000; // 1 minute
        // First entry: reaches step 2 then window expires
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(30_000_000, &[false, true, false]), 3);
        state.update(make_event(120_000_000, &[false, false, true]), 3); // outside window
        // Second entry: reaches step 3
        state.update(make_event(200_000_000, &[true, false, false]), 3);
        state.update(make_event(210_000_000, &[false, true, false]), 3);
        state.update(make_event(220_000_000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    // --- FunnelMode bitmask tests ---

    #[test]
    fn test_funnel_mode_default_is_zero() {
        assert_eq!(FunnelMode::DEFAULT.bits(), 0);
        assert!(FunnelMode::DEFAULT.is_default());
    }

    #[test]
    fn test_funnel_mode_individual_flags() {
        assert_eq!(FunnelMode::STRICT_DEDUPLICATION.bits(), 0x01);
        assert_eq!(FunnelMode::STRICT_ORDER.bits(), 0x02);
        assert_eq!(FunnelMode::TIMESTAMP_DEDUP.bits(), 0x04);
        assert_eq!(FunnelMode::STRICT_INCREASE.bits(), 0x08);
        assert_eq!(FunnelMode::STRICT_ONCE.bits(), 0x10);
        assert_eq!(FunnelMode::ALLOW_REENTRY.bits(), 0x20);
    }

    #[test]
    fn test_funnel_mode_combinable() {
        let mode = FunnelMode::STRICT_DEDUPLICATION.with(FunnelMode::STRICT_INCREASE);
        assert!(mode.has(FunnelMode::STRICT_DEDUPLICATION));
        assert!(mode.has(FunnelMode::STRICT_INCREASE));
        assert!(!mode.has(FunnelMode::STRICT_ORDER));
        assert!(!mode.is_default());
    }

    #[test]
    fn test_funnel_mode_has_self() {
        // Each flag should contain itself
        let flags = [
            FunnelMode::STRICT_DEDUPLICATION,
            FunnelMode::STRICT_ORDER,
            FunnelMode::TIMESTAMP_DEDUP,
            FunnelMode::STRICT_INCREASE,
            FunnelMode::STRICT_ONCE,
            FunnelMode::ALLOW_REENTRY,
        ];
        for flag in flags {
            assert!(flag.has(flag));
        }
    }

    #[test]
    fn test_funnel_mode_from_bits_roundtrip() {
        let mode = FunnelMode::from_bits(0x13);
        assert!(mode.has(FunnelMode::STRICT_DEDUPLICATION));
        assert!(mode.has(FunnelMode::STRICT_ORDER));
        assert!(mode.has(FunnelMode::STRICT_ONCE));
        assert!(!mode.has(FunnelMode::TIMESTAMP_DEDUP));
        assert_eq!(mode.bits(), 0x13);
    }

    #[test]
    fn test_funnel_mode_parse_mode_str() {
        assert_eq!(
            FunnelMode::parse_mode_str("strict"),
            Some(FunnelMode::STRICT_DEDUPLICATION)
        );
        assert_eq!(
            FunnelMode::parse_mode_str("strict_order"),
            Some(FunnelMode::STRICT_ORDER)
        );
        // strict_deduplication is a ClickHouse alias for strict
        assert_eq!(
            FunnelMode::parse_mode_str("strict_deduplication"),
            Some(FunnelMode::STRICT_DEDUPLICATION)
        );
        // timestamp_dedup is our extension mode
        assert_eq!(
            FunnelMode::parse_mode_str("timestamp_dedup"),
            Some(FunnelMode::TIMESTAMP_DEDUP)
        );
        assert_eq!(
            FunnelMode::parse_mode_str("strict_increase"),
            Some(FunnelMode::STRICT_INCREASE)
        );
        assert_eq!(
            FunnelMode::parse_mode_str("strict_once"),
            Some(FunnelMode::STRICT_ONCE)
        );
        assert_eq!(
            FunnelMode::parse_mode_str("allow_reentry"),
            Some(FunnelMode::ALLOW_REENTRY)
        );
        assert_eq!(FunnelMode::parse_mode_str("unknown"), None);
        assert_eq!(FunnelMode::parse_mode_str(""), None);
    }

    #[test]
    fn test_funnel_mode_display() {
        assert_eq!(FunnelMode::DEFAULT.to_string(), "default");
        assert_eq!(
            FunnelMode::STRICT_DEDUPLICATION.to_string(),
            "strict_deduplication"
        );
        assert_eq!(
            FunnelMode::STRICT_DEDUPLICATION
                .with(FunnelMode::STRICT_INCREASE)
                .to_string(),
            "strict_deduplication+strict_increase"
        );
    }

    #[test]
    fn test_funnel_mode_with_is_commutative() {
        let a = FunnelMode::STRICT_DEDUPLICATION.with(FunnelMode::STRICT_ORDER);
        let b = FunnelMode::STRICT_ORDER.with(FunnelMode::STRICT_DEDUPLICATION);
        assert_eq!(a, b);
    }

    // --- parse_modes tests ---

    #[test]
    fn test_parse_modes_empty_string() {
        assert_eq!(FunnelMode::parse_modes("").unwrap(), FunnelMode::DEFAULT);
    }

    #[test]
    fn test_parse_modes_whitespace_only() {
        assert_eq!(FunnelMode::parse_modes("  ").unwrap(), FunnelMode::DEFAULT);
    }

    #[test]
    fn test_parse_modes_single() {
        assert_eq!(
            FunnelMode::parse_modes("strict").unwrap(),
            FunnelMode::STRICT_DEDUPLICATION
        );
    }

    #[test]
    fn test_parse_modes_two_comma_separated() {
        let mode = FunnelMode::parse_modes("strict_increase, strict_once").unwrap();
        assert!(mode.has(FunnelMode::STRICT_INCREASE));
        assert!(mode.has(FunnelMode::STRICT_ONCE));
        assert!(!mode.has(FunnelMode::STRICT_DEDUPLICATION));
    }

    #[test]
    fn test_parse_modes_no_whitespace() {
        let mode = FunnelMode::parse_modes("strict,strict_order").unwrap();
        assert!(mode.has(FunnelMode::STRICT_DEDUPLICATION));
        assert!(mode.has(FunnelMode::STRICT_ORDER));
    }

    #[test]
    fn test_parse_modes_extra_whitespace() {
        let mode = FunnelMode::parse_modes("  strict_increase ,  strict_once  ").unwrap();
        assert!(mode.has(FunnelMode::STRICT_INCREASE));
        assert!(mode.has(FunnelMode::STRICT_ONCE));
    }

    #[test]
    fn test_parse_modes_all_clickhouse_modes() {
        // ClickHouse-compatible modes: strict_deduplication is an alias for strict
        let mode = FunnelMode::parse_modes(
            "strict, strict_order, strict_deduplication, strict_increase, strict_once, allow_reentry",
        )
        .unwrap();
        assert!(mode.has(FunnelMode::STRICT_DEDUPLICATION)); // both 'strict' and 'strict_deduplication' set this
        assert!(mode.has(FunnelMode::STRICT_ORDER));
        assert!(!mode.has(FunnelMode::TIMESTAMP_DEDUP)); // not set by ClickHouse mode names
        assert!(mode.has(FunnelMode::STRICT_INCREASE));
        assert!(mode.has(FunnelMode::STRICT_ONCE));
        assert!(mode.has(FunnelMode::ALLOW_REENTRY));
    }

    #[test]
    fn test_parse_modes_all_modes_including_extensions() {
        // All modes including our extension mode
        let mode = FunnelMode::parse_modes(
            "strict, strict_order, timestamp_dedup, strict_increase, strict_once, allow_reentry",
        )
        .unwrap();
        assert!(mode.has(FunnelMode::STRICT_DEDUPLICATION));
        assert!(mode.has(FunnelMode::STRICT_ORDER));
        assert!(mode.has(FunnelMode::TIMESTAMP_DEDUP));
        assert!(mode.has(FunnelMode::STRICT_INCREASE));
        assert!(mode.has(FunnelMode::STRICT_ONCE));
        assert!(mode.has(FunnelMode::ALLOW_REENTRY));
    }

    #[test]
    fn test_parse_modes_invalid_returns_err() {
        let err = FunnelMode::parse_modes("strict, invalid_mode").unwrap_err();
        assert_eq!(err, "invalid_mode");
    }

    #[test]
    fn test_parse_modes_trailing_comma() {
        // Trailing comma produces an empty token which is skipped
        let mode = FunnelMode::parse_modes("strict,").unwrap();
        assert_eq!(mode, FunnelMode::STRICT_DEDUPLICATION);
    }

    #[test]
    fn test_parse_modes_duplicate_mode() {
        // Duplicate mode is idempotent (OR of same bit)
        let mode = FunnelMode::parse_modes("strict, strict").unwrap();
        assert_eq!(mode, FunnelMode::STRICT_DEDUPLICATION);
    }

    // --- strict_increase mode tests ---

    #[test]
    fn test_strict_increase_same_timestamp_stops_funnel() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_INCREASE;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(0, &[false, true, false]), 3); // same ts → skipped
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_strict_increase_increasing_timestamps_ok() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_INCREASE;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1, &[false, true, false]), 3); // 1 > 0
        state.update(make_event(2, &[false, false, true]), 3); // 2 > 1
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_strict_increase_mixed_same_and_increasing() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_INCREASE;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1000, &[false, true, false]), 3); // increasing, matches
        state.update(make_event(1000, &[false, false, true]), 3); // same ts → skipped
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_strict_increase_skips_then_matches_later() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_INCREASE;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(0, &[false, true, false]), 3); // same ts → skipped
        state.update(make_event(1000, &[false, true, false]), 3); // increasing → matches
        state.update(make_event(2000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_strict_increase_all_same_timestamp_entry_only() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_INCREASE;
        state.update(make_event(0, &[true, false]), 2);
        state.update(make_event(0, &[false, true]), 2);
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_strict_increase_by_one_microsecond() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_INCREASE;
        state.update(make_event(0, &[true, false]), 2);
        state.update(make_event(1, &[false, true]), 2); // 1us increase
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_strict_increase_empty() {
        let mut state = WindowFunnelState::new();
        state.mode = FunnelMode::STRICT_INCREASE;
        assert_eq!(state.finalize(), 0);
    }

    // --- strict_once mode tests ---

    #[test]
    fn test_strict_once_multi_condition_event_advances_only_one() {
        // Without strict_once, an event matching cond1 AND cond2 can advance 2 steps.
        // With strict_once, it advances only 1 step per event.
        let mut state_default = WindowFunnelState::new();
        state_default.window_size_us = 3_600_000_000;
        state_default.update(make_event(0, &[true, false, false]), 3);
        state_default.update(make_event(1000, &[false, true, true]), 3); // cond1+cond2
        // Default: matches step 1 (cond[1]), then step 2 (cond[2]) on same event
        let default_result = state_default.finalize();

        let mut state_once = WindowFunnelState::new();
        state_once.window_size_us = 3_600_000_000;
        state_once.mode = FunnelMode::STRICT_ONCE;
        state_once.update(make_event(0, &[true, false, false]), 3);
        state_once.update(make_event(1000, &[false, true, true]), 3); // cond1+cond2
        let once_result = state_once.finalize();

        // strict_once should prevent advancing more than 1 step per event
        assert!(once_result <= default_result);
        assert_eq!(once_result, 2); // step 0 (entry) + step 1 (from event at 1000)
    }

    #[test]
    fn test_strict_once_sequential_single_conditions() {
        // When each event satisfies only one condition, strict_once has no effect
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_ONCE;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1000, &[false, true, false]), 3);
        state.update(make_event(2000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_strict_once_triple_condition_event() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_ONCE;
        state.update(make_event(0, &[true, true, true, true]), 4); // all conditions on entry
        state.update(make_event(1000, &[false, true, true, true]), 4);
        // Entry matches step 0. Next event: strict_once means only step 1 advances.
        // Need another event for step 2 and 3.
        state.update(make_event(2000, &[false, false, true, true]), 4);
        state.update(make_event(3000, &[false, false, false, true]), 4);
        assert_eq!(state.finalize(), 4);
    }

    #[test]
    fn test_strict_once_empty() {
        let mut state = WindowFunnelState::new();
        state.mode = FunnelMode::STRICT_ONCE;
        assert_eq!(state.finalize(), 0);
    }

    // --- allow_reentry mode tests ---

    #[test]
    fn test_allow_reentry_longer_chain_from_reentry() {
        // Reentry should find a longer chain
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::ALLOW_REENTRY;
        state.update(make_event(0, &[true, false, false]), 3); // entry 1
        state.update(make_event(1000, &[false, true, false]), 3); // step 1
        // Entry fires again: reset chain
        state.update(make_event(2000, &[true, false, false]), 3); // reentry
        state.update(make_event(3000, &[false, true, false]), 3); // step 1 (from reentry)
        state.update(make_event(4000, &[false, false, true]), 3); // step 2 (from reentry)
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_allow_reentry_no_second_entry() {
        // Without reentry trigger, behaves like default
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::ALLOW_REENTRY;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1000, &[false, true, false]), 3);
        state.update(make_event(2000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_allow_reentry_multiple_reentries() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::ALLOW_REENTRY;
        state.update(make_event(0, &[true, false]), 2); // entry 1
        state.update(make_event(1000, &[true, false]), 2); // reentry 1
        state.update(make_event(2000, &[true, false]), 2); // reentry 2
        state.update(make_event(3000, &[false, true]), 2); // step 1
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_allow_reentry_resets_from_correct_point() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 50_000; // 50us window
        state.mode = FunnelMode::ALLOW_REENTRY;
        // First entry: window expires before step 1
        state.update(make_event(0, &[true, false]), 2);
        state.update(make_event(100_000, &[true, false]), 2); // reentry at 100ms
        state.update(make_event(120_000, &[false, true]), 2); // 20us after reentry, in window
        assert_eq!(state.finalize(), 2);
    }

    #[test]
    fn test_allow_reentry_empty() {
        let mut state = WindowFunnelState::new();
        state.mode = FunnelMode::ALLOW_REENTRY;
        assert_eq!(state.finalize(), 0);
    }

    // --- Combined mode tests ---

    #[test]
    fn test_strict_plus_strict_increase() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_DEDUPLICATION.with(FunnelMode::STRICT_INCREASE);
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1000, &[false, true, false]), 3);
        state.update(make_event(2000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_strict_order_plus_strict_increase_both_enforce() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_ORDER.with(FunnelMode::STRICT_INCREASE);
        // strict_increase blocks same-ts, strict_order blocks earlier conditions
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(0, &[false, true, false]), 3); // same ts → strict_increase skips
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_strict_dedup_plus_strict_increase() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::TIMESTAMP_DEDUP.with(FunnelMode::STRICT_INCREASE);
        state.update(make_event(0, &[true, false]), 2);
        state.update(make_event(0, &[false, true]), 2); // both modes block same-ts
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_strict_once_plus_strict_increase() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::STRICT_ONCE.with(FunnelMode::STRICT_INCREASE);
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1000, &[false, true, true]), 3); // strict_once: only step 1
        state.update(make_event(2000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_allow_reentry_plus_strict_order() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::ALLOW_REENTRY.with(FunnelMode::STRICT_ORDER);
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1000, &[false, true, false]), 3);
        // Reentry fires, resets chain
        state.update(make_event(2000, &[true, false, false]), 3);
        state.update(make_event(3000, &[false, true, false]), 3);
        state.update(make_event(4000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_all_modes_combined() {
        // Stress test: all modes at once with clean sequential data
        let mode = FunnelMode::STRICT_DEDUPLICATION
            .with(FunnelMode::STRICT_ORDER)
            .with(FunnelMode::TIMESTAMP_DEDUP)
            .with(FunnelMode::STRICT_INCREASE)
            .with(FunnelMode::STRICT_ONCE);
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = mode;
        state.update(make_event(0, &[true, false, false]), 3);
        state.update(make_event(1000, &[false, true, false]), 3);
        state.update(make_event(2000, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    // --- Session 11: DuckDB zero-initialized target combine tests ---
    // DuckDB's segment tree creates fresh zero-initialized target states
    // and combines source states into them via combine_in_place. These tests
    // verify that ALL configuration fields are propagated correctly.

    #[test]
    fn test_combine_in_place_zero_target_propagates_window_size() {
        // Simulate DuckDB: fresh target + configured source
        let mut target = WindowFunnelState::new(); // zero-initialized
        let mut source = WindowFunnelState::new();
        source.window_size_us = 3_600_000_000;
        source.update(make_event(0, &[true, false]), 2);
        source.update(make_event(1_000_000, &[false, true]), 2);

        target.combine_in_place(&source);
        assert_eq!(target.window_size_us, 3_600_000_000);
        assert_eq!(target.finalize(), 2);
    }

    #[test]
    fn test_combine_in_place_zero_target_propagates_mode() {
        let mut target = WindowFunnelState::new();
        let mut source = WindowFunnelState::new();
        source.window_size_us = 3_600_000_000;
        source.mode = FunnelMode::STRICT_INCREASE;
        source.update(make_event(0, &[true, false]), 2);
        source.update(make_event(1000, &[false, true]), 2);

        target.combine_in_place(&source);
        assert_eq!(target.mode, FunnelMode::STRICT_INCREASE);
        assert_eq!(target.window_size_us, 3_600_000_000);
        assert_eq!(target.finalize(), 2);
    }

    #[test]
    fn test_combine_in_place_zero_target_propagates_num_conditions() {
        let mut target = WindowFunnelState::new();
        let mut source = WindowFunnelState::new();
        source.window_size_us = 3_600_000_000;
        source.update(make_event(0, &[true, false, false, false, false]), 5);

        target.combine_in_place(&source);
        assert_eq!(target.num_conditions, 5);
    }

    #[test]
    fn test_combine_in_place_zero_target_chain_finalize() {
        // Chain: zero target + source1 + source2 → finalize
        let mut target = WindowFunnelState::new();
        let mut s1 = WindowFunnelState::new();
        s1.window_size_us = 3_600_000_000;
        s1.mode = FunnelMode::STRICT_DEDUPLICATION;
        s1.update(make_event(0, &[true, false, false]), 3);

        let mut s2 = WindowFunnelState::new();
        s2.window_size_us = 3_600_000_000;
        s2.update(make_event(1000, &[false, true, false]), 3);
        s2.update(make_event(2000, &[false, false, true]), 3);

        target.combine_in_place(&s1);
        target.combine_in_place(&s2);
        assert_eq!(target.window_size_us, 3_600_000_000);
        assert_eq!(target.mode, FunnelMode::STRICT_DEDUPLICATION);
        assert_eq!(target.finalize(), 3);
    }

    #[test]
    fn test_combine_in_place_existing_window_not_overwritten() {
        // If target already has window_size, it should NOT be overwritten
        let mut target = WindowFunnelState::new();
        target.window_size_us = 1_000_000; // 1 second
        let mut source = WindowFunnelState::new();
        source.window_size_us = 3_600_000_000; // 1 hour

        target.combine_in_place(&source);
        // Target's window_size should be preserved (first-write-wins)
        assert_eq!(target.window_size_us, 1_000_000);
    }

    // ── Coverage gap tests: mode combination edge cases ──

    #[test]
    fn test_strict_dedup_plus_allow_reentry() {
        // TIMESTAMP_DEDUP + ALLOW_REENTRY: dedup skips same-timestamp
        // events after the previous matched step, and reentry resets the
        // chain when entry condition fires again.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::TIMESTAMP_DEDUP.with(FunnelMode::ALLOW_REENTRY);
        // Entry at t=100
        state.update(make_event(100, &[true, false, false]), 3);
        // Step 2 at t=100 (same ts as entry) → STRICT_DEDUP should skip
        state.update(make_event(100, &[false, true, false]), 3);
        // Step 2 at t=200 (different ts) → should advance
        state.update(make_event(200, &[false, true, false]), 3);
        // Step 3 at t=300 → should complete
        state.update(make_event(300, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_strict_dedup_plus_allow_reentry_reset_mid_chain() {
        // Reentry at same timestamp as previous match should reset
        // but dedup should then skip same-timestamp advancement.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::TIMESTAMP_DEDUP.with(FunnelMode::ALLOW_REENTRY);
        // Entry at t=100, advance to step 2 at t=200
        state.update(make_event(100, &[true, false, false]), 3);
        state.update(make_event(200, &[false, true, false]), 3);
        // Reentry at t=300 → resets chain
        state.update(make_event(300, &[true, false, false]), 3);
        // Step 2 at t=300 (same ts as reentry) → dedup skips
        state.update(make_event(300, &[false, true, false]), 3);
        // Step 2 at t=400 (different ts) → should advance
        state.update(make_event(400, &[false, true, false]), 3);
        // Step 3 at t=500
        state.update(make_event(500, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }

    #[test]
    fn test_strict_dedup_plus_strict_order() {
        // TIMESTAMP_DEDUP + STRICT_ORDER: dedup skips same-ts events,
        // and strict_order breaks if earlier conditions appear between steps.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.mode = FunnelMode::TIMESTAMP_DEDUP.with(FunnelMode::STRICT_ORDER);
        state.update(make_event(100, &[true, false, false]), 3);
        // Step 2 at same ts as entry → dedup skips
        state.update(make_event(100, &[false, true, false]), 3);
        // Step 2 at different ts → should advance
        state.update(make_event(200, &[false, true, false]), 3);
        // Step 3 at different ts
        state.update(make_event(300, &[false, false, true]), 3);
        assert_eq!(state.finalize(), 3);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;

    use proptest::prelude::*;

    proptest! {
        #[test]
        fn finalize_bounded_by_num_conditions(
            num_events in 1..=50usize,
            num_conditions in 2..=8usize,
        ) {
            let mut state = WindowFunnelState::new();
            state.window_size_us = i64::MAX;
            for i in 0..num_events {
                let bitmask = 1u32 << (i % num_conditions);
                state.update(Event::new(i64::try_from(i).unwrap(), bitmask), num_conditions);
            }
            let result = state.finalize();
            prop_assert!(result >= 0);
            prop_assert!(result <= i64::try_from(num_conditions).unwrap());
        }

        #[test]
        fn empty_state_returns_zero(
            num_conditions in 0..=8usize,
        ) {
            let mut state = WindowFunnelState::new();
            state.num_conditions = num_conditions;
            prop_assert_eq!(state.finalize(), 0);
        }

        #[test]
        fn complete_funnel_reaches_every_step(
            window_us in 1_000_000i64..10_000_000_000,
            num_conditions in 2..=5usize,
        ) {
            // One event per step, in order, inside the window: every step is reached.
            let mut state = WindowFunnelState::new();
            state.window_size_us = window_us;
            for i in 0..num_conditions {
                let bitmask = 1u32 << i;
                state.update(Event::new(i64::try_from(i).unwrap(), bitmask), num_conditions);
            }
            let result = state.finalize();
            prop_assert_eq!(result, i64::try_from(num_conditions).unwrap());
        }

        // --- 32-condition property tests ---

        #[test]
        fn finalize_bounded_wide_conditions(
            num_events in 1..=50usize,
            num_conditions in 9..=32usize,
        ) {
            let mut state = WindowFunnelState::new();
            state.window_size_us = i64::MAX;
            for i in 0..num_events {
                let bitmask = 1u32 << (i % num_conditions);
                state.update(Event::new(i64::try_from(i).unwrap(), bitmask), num_conditions);
            }
            let result = state.finalize();
            prop_assert!(result >= 0);
            prop_assert!(result <= i64::try_from(num_conditions).unwrap());
        }

        #[test]
        fn complete_funnel_wide_conditions(
            num_conditions in 9..=32usize,
        ) {
            // A complete sequence of conditions 0..n should reach n steps
            let mut state = WindowFunnelState::new();
            state.window_size_us = i64::MAX;
            for i in 0..num_conditions {
                let bitmask = 1u32 << i;
                state.update(Event::new(i64::try_from(i).unwrap(), bitmask), num_conditions);
            }
            let result = state.finalize();
            prop_assert_eq!(result, i64::try_from(num_conditions).unwrap());
        }

    }
}

#[cfg(test)]
mod finalize_events_tests {
    use super::*;

    fn make_event(ts: i64, conds: &[bool]) -> Event {
        Event::from_bools(ts, conds)
    }

    fn state_with(
        window_us: i64,
        mode: FunnelMode,
        events: &[(i64, &[bool])],
    ) -> WindowFunnelState {
        let mut state = WindowFunnelState::new();
        state.window_size_us = window_us;
        state.mode = mode;
        for &(ts, conds) in events {
            state.update(make_event(ts, conds), conds.len());
        }
        state
    }

    #[test]
    fn test_events_empty_state() {
        let mut state = WindowFunnelState::new();
        assert_eq!(state.finalize_events(), Vec::<i64>::new());
    }

    #[test]
    fn test_events_complete_funnel() {
        let mut state = state_with(
            3_600_000_000,
            FunnelMode::DEFAULT,
            &[
                (0, &[true, false, false]),
                (1_000_000, &[false, true, false]),
                (2_000_000, &[false, false, true]),
            ],
        );
        assert_eq!(state.finalize_events(), vec![0, 1_000_000, 2_000_000]);
    }

    #[test]
    fn test_events_partial_funnel() {
        let mut state = state_with(
            3_600_000_000,
            FunnelMode::DEFAULT,
            &[
                (0, &[true, false, false]),
                (1_000_000, &[false, true, false]),
            ],
        );
        assert_eq!(state.finalize_events(), vec![0, 1_000_000]);
    }

    #[test]
    fn test_events_no_entry_returns_empty() {
        let mut state = state_with(
            3_600_000_000,
            FunnelMode::DEFAULT,
            &[
                (0, &[false, true, false]),
                (1_000_000, &[false, false, true]),
            ],
        );
        assert_eq!(state.finalize_events(), Vec::<i64>::new());
    }

    #[test]
    fn test_events_multi_step_event_repeats_timestamp() {
        // One event satisfying conditions 2 and 3 advances two steps and
        // contributes its timestamp twice.
        let mut state = state_with(
            3_600_000_000,
            FunnelMode::DEFAULT,
            &[
                (0, &[true, false, false]),
                (1_000_000, &[false, true, true]),
            ],
        );
        assert_eq!(state.finalize_events(), vec![0, 1_000_000, 1_000_000]);
    }

    #[test]
    fn test_events_best_chain_wins_over_earlier_shorter() {
        // First entry only reaches step 1 (next event out of window);
        // second entry completes the funnel.
        let mut state = state_with(
            5_000_000,
            FunnelMode::DEFAULT,
            &[
                (0, &[true, false]),
                (10_000_000, &[true, false]),
                (11_000_000, &[false, true]),
            ],
        );
        assert_eq!(state.finalize_events(), vec![10_000_000, 11_000_000]);
    }

    #[test]
    fn test_events_earliest_chain_wins_ties() {
        // Both entries reach the full 2 steps; the earliest entry's chain is
        // returned (mirrors finalize's greedy order).
        let mut state = state_with(
            5_000_000,
            FunnelMode::DEFAULT,
            &[
                (0, &[true, false]),
                (1_000_000, &[false, true]),
                (2_000_000, &[true, false]),
                (3_000_000, &[false, true]),
            ],
        );
        assert_eq!(state.finalize_events(), vec![0, 1_000_000]);
    }

    #[test]
    fn test_events_window_boundary_excluded() {
        let mut state = state_with(
            1_000_000,
            FunnelMode::DEFAULT,
            &[(0, &[true, false]), (2_000_000, &[false, true])],
        );
        // Second event is outside the window: only the entry is matched.
        assert_eq!(state.finalize_events(), vec![0]);
    }

    #[test]
    fn test_events_allow_reentry_records_reset_chain() {
        // Re-entry at t=2s resets the chain; the winning chain starts there.
        let mut state = state_with(
            10_000_000,
            FunnelMode::ALLOW_REENTRY,
            &[
                (0, &[true, false, false]),
                (1_000_000, &[false, true, false]),
                (2_000_000, &[true, false, false]),
                (3_000_000, &[false, true, false]),
                (4_000_000, &[false, false, true]),
            ],
        );
        assert_eq!(
            state.finalize_events(),
            vec![2_000_000, 3_000_000, 4_000_000]
        );
    }

    #[test]
    fn test_events_strict_once_one_step_per_event() {
        let mut state = state_with(
            3_600_000_000,
            FunnelMode::STRICT_ONCE,
            &[
                (0, &[true, false, false]),
                (1_000_000, &[false, true, true]),
            ],
        );
        // strict_once: the dual-condition event advances only one step.
        assert_eq!(state.finalize_events(), vec![0, 1_000_000]);
    }

    /// A finalize-parity scenario: window, mode, and event list.
    type Scenario = (i64, FunnelMode, &'static [(i64, &'static [bool])]);

    #[test]
    fn test_events_length_always_matches_finalize() {
        // finalize_events().len() must equal finalize() across modes/shapes.
        let scenarios: &[Scenario] = &[
            (
                5_000_000,
                FunnelMode::DEFAULT,
                &[
                    (0, &[true, false, true]),
                    (1_000_000, &[false, true, false]),
                    (2_000_000, &[true, false, false]),
                    (7_000_000, &[false, false, true]),
                ],
            ),
            (
                10_000_000,
                FunnelMode::STRICT_DEDUPLICATION,
                &[
                    (0, &[true, false, false]),
                    (1_000_000, &[false, true, false]),
                    (2_000_000, &[false, true, true]),
                ],
            ),
            (
                10_000_000,
                FunnelMode::STRICT_ORDER,
                &[
                    (0, &[true, false, false]),
                    (1_000_000, &[true, false, false]),
                    (2_000_000, &[false, true, false]),
                ],
            ),
            (
                10_000_000,
                FunnelMode::STRICT_INCREASE,
                &[
                    (0, &[true, false, false]),
                    (0, &[false, true, false]),
                    (1_000_000, &[false, true, false]),
                    (2_000_000, &[false, false, true]),
                ],
            ),
        ];
        for (idx, &(window, mode, events)) in scenarios.iter().enumerate() {
            let mut a = state_with(window, mode, events);
            let mut b = state_with(window, mode, events);
            let steps = a.finalize();
            let timestamps = b.finalize_events();
            assert_eq!(
                i64::try_from(timestamps.len()).unwrap(),
                steps,
                "scenario {idx}: length must equal finalize() step count"
            );
        }
    }

    #[test]
    fn single_step_funnel_stops_at_first_match_in_every_mode() {
        // CORR-2 regression: a 1-step funnel completes on the first matching
        // event, so `finalize_events` must return the FIRST matching timestamp
        // (not the last) across all modes.
        let modes = [
            FunnelMode::DEFAULT,
            FunnelMode::STRICT_DEDUPLICATION,
            FunnelMode::STRICT_ORDER,
            FunnelMode::STRICT_INCREASE,
            FunnelMode::TIMESTAMP_DEDUP,
            FunnelMode::STRICT_ONCE,
            FunnelMode::STRICT_ORDER.with(FunnelMode::ALLOW_REENTRY),
        ];
        for mode in modes {
            let mut state = state_with(
                3_600_000_000,
                mode,
                &[
                    (0, &[false]),
                    (1_000_000, &[true]),
                    (2_000_000, &[true]),
                    (3_000_000, &[true]),
                ],
            );
            assert_eq!(state.finalize(), 1, "mode {mode}");
            assert_eq!(state.finalize_events(), vec![1_000_000], "mode {mode}");
        }
    }

    #[test]
    fn negative_window_does_not_wrap_to_u64_max() {
        // CORR-4: direct Rust callers setting a negative `window_size_us` must
        // get a 0-length window rather than wrapping to `u64::MAX`.
        let mut state = WindowFunnelState::new();
        state.window_size_us = -1;
        state.update(make_event(0, &[true, false]), 2);
        state.update(make_event(10_000_000, &[false, true]), 2);
        assert_eq!(state.finalize(), 1);
    }
}

#[cfg(test)]
mod infinity_tests {
    use super::*;
    use crate::common::event::Event;

    /// An event at `'infinity'` (`i64::MAX`) is outside any finite window of an
    /// entry at '-infinity'; a wrapped difference would put it inside.
    #[test]
    fn test_scan_window_saturates_at_infinity() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 3_600_000_000;
        state.update(Event::new(-i64::MAX, 0b01), 2);
        state.update(Event::new(i64::MAX, 0b10), 2);
        assert_eq!(
            state.finalize(),
            1,
            "infinitely distant step must not match"
        );
        assert_eq!(state.finalize_events(), vec![-i64::MAX]);
    }
}

// Expected values checked against ClickHouse 26.9.8.3 (`clickhouse local`,
// `windowFunnel`, whole-second `DateTime` timestamps). Where ClickHouse has
// a defect (a lost chain under `strict_increase`, row-order dependence under
// `strict_deduplication` + `strict_once`), the expected value comes from an
// exhaustive reference that follows ClickHouse's algorithm but keeps every
// chain and orders tied rows canonically; ClickHouse's answer is noted.
#[cfg(test)]
mod clickhouse_parity_tests {
    use super::*;

    const S: i64 = 1_000_000;

    #[test]
    fn ch_entry_row_fills_later_steps() {
        // ClickHouse 26.9.8.3 windowFunnel returns 3.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT;
        s.update(Event::new(0, 0b11), 3);
        s.update(Event::new(S, 0b100), 3);
        assert_eq!(s.finalize(), 3);
    }

    #[test]
    fn ch_strict_increase_checked_per_step() {
        // ClickHouse 26.9.8.3 windowFunnel returns 2.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT.with(FunnelMode::STRICT_INCREASE);
        s.update(Event::new(0, 0b1), 3);
        s.update(Event::new(S, 0b110), 3);
        assert_eq!(s.finalize(), 2);
    }

    #[test]
    fn ch_strict_order_later_step_early_stops() {
        // ClickHouse 26.9.8.3 windowFunnel returns 1.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT.with(FunnelMode::STRICT_ORDER);
        s.update(Event::new(0, 0b1), 3);
        s.update(Event::new(S, 0b100), 3);
        s.update(Event::new(2 * S, 0b10), 3);
        s.update(Event::new(3 * S, 0b100), 3);
        assert_eq!(s.finalize(), 1);
    }

    #[test]
    fn ch_strict_order_entry_repeat_restarts() {
        // ClickHouse 26.9.8.3 windowFunnel returns 3.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT.with(FunnelMode::STRICT_ORDER);
        s.update(Event::new(0, 0b1), 3);
        s.update(Event::new(S, 0b10), 3);
        s.update(Event::new(2 * S, 0b1), 3);
        s.update(Event::new(3 * S, 0b100), 3);
        assert_eq!(s.finalize(), 3);
    }

    #[test]
    fn ch_strict_order_step_repeat_overwrites() {
        // ClickHouse 26.9.8.3 windowFunnel returns 3.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT.with(FunnelMode::STRICT_ORDER);
        s.update(Event::new(0, 0b1), 3);
        s.update(Event::new(S, 0b10), 3);
        s.update(Event::new(2 * S, 0b10), 3);
        s.update(Event::new(3 * S, 0b100), 3);
        assert_eq!(s.finalize(), 3);
    }

    #[test]
    fn ch_allow_reentry_skips_early_steps() {
        // ClickHouse 26.9.8.3 windowFunnel returns 3.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT
            .with(FunnelMode::STRICT_ORDER)
            .with(FunnelMode::ALLOW_REENTRY);
        s.update(Event::new(0, 0b1), 3);
        s.update(Event::new(S, 0b10), 3);
        s.update(Event::new(2 * S, 0b1), 3);
        s.update(Event::new(3 * S, 0b100), 3);
        assert_eq!(s.finalize(), 3);
    }

    #[test]
    fn ch_allow_reentry_keeps_reached_level() {
        // ClickHouse 26.9.8.3 windowFunnel returns 2.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT
            .with(FunnelMode::STRICT_ORDER)
            .with(FunnelMode::ALLOW_REENTRY);
        s.update(Event::new(0, 0b1), 3);
        s.update(Event::new(S, 0b10), 3);
        s.update(Event::new(2 * S, 0b1), 3);
        assert_eq!(s.finalize(), 2);
    }

    #[test]
    fn ch_dedup_stops_on_repeat_even_if_advancing() {
        // ClickHouse 26.9.8.3 windowFunnel returns 2.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT.with(FunnelMode::STRICT_DEDUPLICATION);
        s.update(Event::new(0, 0b1), 3);
        s.update(Event::new(S, 0b10), 3);
        s.update(Event::new(2 * S, 0b110), 3);
        assert_eq!(s.finalize(), 2);
    }

    #[test]
    fn ch_dedup_ignores_entry_repeats() {
        // ClickHouse 26.9.8.3 windowFunnel returns 2.
        let mut s = WindowFunnelState::new();
        s.window_size_us = S;
        s.mode = FunnelMode::DEFAULT
            .with(FunnelMode::STRICT_DEDUPLICATION)
            .with(FunnelMode::STRICT_INCREASE)
            .with(FunnelMode::STRICT_ONCE);
        s.update(Event::new(0, 0b1), 2);
        s.update(Event::new(S, 0b1), 2);
        s.update(Event::new(S, 0b10), 2);
        assert_eq!(s.finalize(), 2);
    }

    #[test]
    fn ch_dedup_sees_expired_levels() {
        // ClickHouse 26.9.8.3 windowFunnel returns 2.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 2 * S;
        s.mode = FunnelMode::DEFAULT.with(FunnelMode::STRICT_DEDUPLICATION);
        s.update(Event::new(0, 0b1), 3);
        s.update(Event::new(S, 0b10), 3);
        s.update(Event::new(5 * S, 0b1), 3);
        s.update(Event::new(6 * S, 0b10), 3);
        s.update(Event::new(7 * S, 0b100), 3);
        assert_eq!(s.finalize(), 2);
    }

    #[test]
    fn ch_ties_ordered_by_condition() {
        // ClickHouse 26.9.8.3 windowFunnel returns 4.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT;
        s.update(Event::new(0, 0b1), 4);
        s.update(Event::new(0, 0b100), 4);
        s.update(Event::new(0, 0b1010), 4);
        assert_eq!(s.finalize(), 4);
    }

    #[test]
    fn ch_strict_once_tie_row() {
        // ClickHouse 26.9.8.3 windowFunnel returns 2.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT.with(FunnelMode::STRICT_ONCE);
        s.update(Event::new(0, 0b10), 2);
        s.update(Event::new(0, 0b11), 2);
        assert_eq!(s.finalize(), 2);
    }

    #[test]
    fn ch_strict_once_one_step_per_row() {
        // ClickHouse 26.9.8.3 windowFunnel returns 1.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT.with(FunnelMode::STRICT_ONCE);
        s.update(Event::new(0, 0b11), 2);
        assert_eq!(s.finalize(), 1);
    }

    #[test]
    fn ch_single_condition() {
        // ClickHouse 26.9.8.3 windowFunnel returns 1.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT;
        s.update(Event::new(3 * S, 0b1), 1);
        assert_eq!(s.finalize(), 1);
    }

    #[test]
    fn ch_window_boundary_inclusive() {
        // ClickHouse 26.9.8.3 windowFunnel returns 2.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 5 * S;
        s.mode = FunnelMode::DEFAULT;
        s.update(Event::new(0, 0b1), 2);
        s.update(Event::new(5 * S, 0b10), 2);
        assert_eq!(s.finalize(), 2);
    }

    #[test]
    fn ch_window_boundary_exclusive() {
        // ClickHouse 26.9.8.3 windowFunnel returns 1.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 5 * S;
        s.mode = FunnelMode::DEFAULT;
        s.update(Event::new(0, 0b1), 2);
        s.update(Event::new(6 * S, 0b10), 2);
        assert_eq!(s.finalize(), 1);
    }

    #[test]
    fn fixed_strict_increase_keeps_earlier_chain() {
        // ClickHouse 26.9.8.3 returns 1 (it loses a valid chain or depends on row order); expected value from the exhaustive reference.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT.with(FunnelMode::STRICT_INCREASE);
        s.update(Event::new(0, 0b1), 2);
        s.update(Event::new(S, 0b1), 2);
        s.update(Event::new(S, 0b10), 2);
        assert_eq!(s.finalize(), 2);
    }

    #[test]
    fn fixed_strict_increase_keeps_earlier_step() {
        // ClickHouse 26.9.8.3 returns 2 (it loses a valid chain or depends on row order); expected value from the exhaustive reference.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::DEFAULT.with(FunnelMode::STRICT_INCREASE);
        s.update(Event::new(0, 0b1), 3);
        s.update(Event::new(S, 0b10), 3);
        s.update(Event::new(2 * S, 0b10), 3);
        s.update(Event::new(2 * S, 0b100), 3);
        assert_eq!(s.finalize(), 3);
    }

    #[test]
    fn fixed_dedup_strict_increase_sees_kept_chain() {
        // ClickHouse 26.9.8.3 returns 3 (it loses a valid chain or depends on row order); expected value from the exhaustive reference.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 7 * S;
        s.mode = FunnelMode::DEFAULT
            .with(FunnelMode::STRICT_DEDUPLICATION)
            .with(FunnelMode::STRICT_INCREASE);
        s.update(Event::new(2 * S, 0b1), 3);
        s.update(Event::new(5 * S, 0b11), 3);
        s.update(Event::new(7 * S, 0b10), 3);
        s.update(Event::new(8 * S, 0b100), 3);
        assert_eq!(s.finalize(), 2);
    }

    #[test]
    fn fixed_dedup_strict_once_tie_order() {
        // ClickHouse 26.9.8.3 returns 2 (it loses a valid chain or depends on row order); expected value from the exhaustive reference.
        let mut s = WindowFunnelState::new();
        s.window_size_us = S;
        s.mode = FunnelMode::DEFAULT
            .with(FunnelMode::STRICT_DEDUPLICATION)
            .with(FunnelMode::STRICT_ONCE);
        s.update(Event::new(2 * S, 0b10), 3);
        s.update(Event::new(2 * S, 0b111), 3);
        s.update(Event::new(3 * S, 0b100), 3);
        assert_eq!(s.finalize(), 2);
    }

    #[test]
    fn dedup_strict_once_result_is_independent_of_row_order() {
        // ClickHouse returns 2 or 3 for these rows depending on insertion order.
        let rows = [(2, 0b010), (2, 0b111), (3, 0b100)];
        let mode = FunnelMode::DEFAULT
            .with(FunnelMode::STRICT_DEDUPLICATION)
            .with(FunnelMode::STRICT_ONCE);
        let orders: [[usize; 3]; 6] = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        let results: Vec<i64> = orders
            .iter()
            .map(|order| {
                let mut s = WindowFunnelState::new();
                s.window_size_us = S;
                s.mode = mode;
                for &i in order {
                    s.update(Event::new(rows[i].0 * S, rows[i].1), 3);
                }
                s.finalize()
            })
            .collect();
        assert!(results.iter().all(|&r| r == results[0]), "{results:?}");
    }

    #[test]
    fn strict_once_large_same_timestamp_group_stays_polynomial() {
        // 200 rows at one timestamp, each matching all 32 conditions. Chain
        // enumeration (ClickHouse's approach) exceeded 6 GiB on a 30-row
        // group; the matching formulation answers directly: 32 distinct rows
        // fill all 32 steps.
        let mut s = WindowFunnelState::new();
        s.window_size_us = S;
        s.mode = FunnelMode::STRICT_ONCE;
        for _ in 0..200 {
            s.update(Event::new(0, u32::MAX), 32);
        }
        assert_eq!(s.finalize(), 32);

        // 31 rows cannot fill 32 steps one row each.
        let mut s = WindowFunnelState::new();
        s.window_size_us = S;
        s.mode = FunnelMode::STRICT_ONCE;
        for _ in 0..31 {
            s.update(Event::new(0, u32::MAX), 32);
        }
        assert_eq!(s.finalize(), 31);
    }

    #[test]
    fn events_follow_the_reported_chain() {
        // c1@0, c1@1, c2@1 under strict_increase: the chain is c1@0 -> c2@1.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.mode = FunnelMode::STRICT_INCREASE;
        s.update(Event::new(0, 0b01), 2);
        s.update(Event::new(S, 0b01), 2);
        s.update(Event::new(S, 0b10), 2);
        assert_eq!(s.finalize_events(), vec![0, S]);
        // One row filling two steps contributes its timestamp twice.
        let mut s = WindowFunnelState::new();
        s.window_size_us = 10 * S;
        s.update(Event::new(5 * S, 0b11), 2);
        assert_eq!(s.finalize_events(), vec![5 * S, 5 * S]);
    }
}

/// Tests written for mutants cargo-mutants found surviving: each pins a
/// behaviour that one operator change in the scan would alter.
#[cfg(test)]
mod mutation_tests {
    use super::*;

    const S: i64 = 1_000_000;

    /// A state with a `window_s`-second window, `mode`, `n` steps and one
    /// event per `(seconds, true conditions)` entry.
    fn state(
        window_s: i64,
        mode: FunnelMode,
        n: usize,
        events: &[(i64, &[usize])],
    ) -> WindowFunnelState {
        let mut state = WindowFunnelState::new();
        state.window_size_us = window_s * S;
        state.mode = mode;
        for &(ts, conds) in events {
            let mut bools = vec![false; n];
            for &c in conds {
                bools[c] = true;
            }
            state.update(Event::from_bools(ts * S, &bools), n);
        }
        state
    }

    /// Two identical rows at one timestamp still enter the funnel (their
    /// conditions are OR-ed, not XOR-ed).
    #[test]
    fn duplicate_rows_at_one_timestamp_enter() {
        let mut s = state(
            10,
            FunnelMode::DEFAULT,
            2,
            &[(0, &[0]), (0, &[0]), (1, &[1])],
        );
        assert_eq!(s.finalize(), 2);
    }

    /// A level holding an older and a newer chain extends the newer one:
    /// only it is still within the window at 20 s.
    #[test]
    fn newer_chain_at_a_level_is_extended() {
        let mut s = state(
            10,
            FunnelMode::DEFAULT,
            3,
            &[(0, &[0]), (1, &[1]), (15, &[0]), (20, &[1, 2])],
        );
        assert_eq!(s.finalize(), 3);
    }

    /// Under `strict_once`, a level offered chains entered at 0 s and 5 s
    /// keeps the later one, which step 3 at 12 s can still extend.
    #[test]
    fn strict_once_level_keeps_latest_entry() {
        let mut s = state(
            10,
            FunnelMode::STRICT_ONCE,
            3,
            &[(0, &[0]), (5, &[1]), (5, &[0, 1]), (12, &[2])],
        );
        assert_eq!(s.finalize(), 3);
    }

    /// `strict_once` respects the window.
    #[test]
    fn strict_once_step_outside_window_is_not_reached() {
        let mut s = state(10, FunnelMode::STRICT_ONCE, 2, &[(0, &[0]), (100, &[1])]);
        assert_eq!(s.finalize(), 1);
    }

    /// Under `strict_once`, a same-timestamp group extends the chain with the
    /// latest entry (5 s), not an earlier one (0 s) that step 4 at 12 s can
    /// no longer reach.
    #[test]
    fn strict_once_extends_latest_entry_base() {
        let mut s = state(
            10,
            FunnelMode::STRICT_ONCE,
            4,
            &[
                (0, &[0]),
                (1, &[1]),
                (5, &[0]),
                (8, &[1]),
                (8, &[2]),
                (8, &[2]),
                (12, &[3]),
            ],
        );
        assert_eq!(s.finalize(), 4);
    }

    /// A complete funnel stops the scan: the first chain to complete is
    /// returned, in both evaluators.
    #[test]
    fn complete_funnel_returns_first_completed_chain() {
        for mode in [FunnelMode::DEFAULT, FunnelMode::STRICT_ONCE] {
            let mut s = state(10, mode, 2, &[(0, &[0]), (1, &[1]), (2, &[0]), (3, &[1])]);
            assert_eq!(s.finalize_events(), vec![0, S], "{mode:?}");
        }
    }

    /// When one event completes the funnel for several chains, the one with
    /// the latest entry is returned: here the row at 5 s, which is both the
    /// entry and step 2, rather than the entry at 0 s.
    #[test]
    fn completing_event_returns_latest_entry_chain() {
        let mut s = state(10, FunnelMode::DEFAULT, 2, &[(0, &[0]), (5, &[0, 1])]);
        assert_eq!(s.finalize_events(), vec![5 * S, 5 * S]);
    }

    /// An incomplete funnel returns the latest-entry chain among those
    /// reaching the most steps.
    #[test]
    fn incomplete_funnel_returns_latest_entry_chain() {
        let mut s = state(
            10,
            FunnelMode::DEFAULT,
            3,
            &[(0, &[0]), (1, &[1]), (2, &[0]), (3, &[1])],
        );
        assert_eq!(s.finalize_events(), vec![2 * S, 3 * S]);
    }

    /// Combining a fresh state into one with a window keeps the window.
    #[test]
    fn combine_with_fresh_state_keeps_window() {
        let mut s = state(10, FunnelMode::DEFAULT, 2, &[(0, &[0]), (5, &[1])]);
        s.combine_in_place(&WindowFunnelState::new());
        assert_eq!(s.finalize(), 2);
    }
}

#[cfg(test)]
mod empty_event_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(5_000))]

        /// Events with no true condition matter only under `strict_order`.
        /// The FFI keeps them while a group's mode is still unknown (its
        /// rows so far had a NULL mode), so in every other mode they must
        /// change neither result.
        #[test]
        fn condition_less_events_are_inert_outside_strict_order(
            events in prop::collection::vec((0i64..8, 0u32..8), 0..12),
            empties in prop::collection::vec(0i64..9, 1..6),
            mode_bits in prop::sample::subsequence(vec![0x01u8, 0x04, 0x08, 0x10], 0..=4),
            window in 0i64..6,
        ) {
            let mode = mode_bits.iter().fold(FunnelMode::DEFAULT, |m, &b| m.with(FunnelMode::from_bits(b)));
            let mut plain = WindowFunnelState::new();
            plain.window_size_us = window;
            plain.mode = mode;
            for &(ts, mask) in &events {
                plain.update(Event::new(ts, mask), 3);
            }
            plain.num_conditions = 3;
            let mut with_empties = plain.clone();
            for &ts in &empties {
                with_empties.events.push(Event::new(ts, 0));
            }
            prop_assert_eq!(with_empties.clone().finalize(), plain.clone().finalize());
            prop_assert_eq!(with_empties.finalize_events(), plain.finalize_events());
        }
    }
}

#[cfg(test)]
mod matcher_tests {
    use super::*;
    use proptest::prelude::*;

    /// Only events that are some step's candidate count as candidates; the
    /// others share one `extend_once` result per step.
    #[test]
    fn is_candidate_marks_events_with_a_candidate_step() {
        let group = [
            Event::new(0, 0b01),
            Event::new(0, 0b00),
            Event::new(0, 0b10),
        ];
        let matcher = Matcher::new(&group, 2);
        assert!(matcher.is_candidate(0));
        assert!(!matcher.is_candidate(1));
        assert!(matcher.is_candidate(2));
    }

    /// The cache key carries the excluded event's conditions inside the
    /// range, including when they are exactly the range. Event 1 is the only
    /// candidate for the second step: excluding it must not reuse the answer
    /// cached for excluding event 0, which has no condition in the range.
    #[test]
    fn cache_distinguishes_excluded_event_covering_the_whole_range() {
        let group = [
            Event::new(0, 0b100),
            Event::new(0, 0b011),
            Event::new(0, 0b001),
        ];
        let mut matcher = Matcher::new(&group, 3);
        assert!(matcher.distinct_events_exist(&group, 0, 2, 0));
        assert!(!matcher.distinct_events_exist(&group, 0, 2, 1));
    }

    /// Events with equal conditions are interchangeable, so a group of any
    /// size costs one cache entry per step range, not one per event. With the
    /// event index in the key, this group of 200 events made 200 entries per
    /// range and `strict_once` over 31 overlapping conditions took seconds.
    #[test]
    fn equal_events_share_cache_entries() {
        let group: Vec<Event> = (0..200).map(|_| Event::new(0, 0x7FFF_FFFF)).collect();
        let mut matcher = Matcher::new(&group, 31);
        for exclude in 0..group.len() {
            assert!(matcher.distinct_events_exist(&group, 0, 31, exclude));
            assert!(matcher.distinct_events_exist(&group, 5, 20, exclude));
        }
        assert_eq!(matcher.cache.len(), 2);
        // Kept candidates stay bounded by `O(steps²)` (`<= 31 * 32`), never
        // growing linearly with `group.len()`.
        assert!(matcher.kept_candidates.len() <= 31 * 32);
    }

    #[test]
    fn strict_once_large_tie_burst_and_state_layout() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<WindowFunnelState>(), 64);

        // 10,000 same-timestamp events across 16 steps: exercises single-pass
        // candidate truncation and non-candidate span skipping without O(N)
        // scratch allocation.
        let mut state = WindowFunnelState::new();
        state.window_size_us = 1_000_000;
        state.window_set = true;
        state.mode = FunnelMode::STRICT_ONCE;
        state.mode_set = true;
        for i in 0..10_000_u32 {
            // Mix overlapping low steps and a late-arriving final step.
            let mask = if i == 9_999 { 1u32 << 15 } else { 0x7FFF };
            state.update(Event::new(42, mask), 16);
        }
        assert_eq!(state.clone().finalize(), 16);
        assert_eq!(state.finalize_events(), vec![42; 16]);
    }

    /// Interleaved non-candidates and kept candidates at the same timestamp
    /// must preserve exact `StepPath` tie-breaking and `strict_deduplication`
    /// stop semantics.
    #[test]
    fn strict_once_interleaved_non_candidates_preserve_tie_breaking() {
        let mut state = WindowFunnelState::new();
        state.window_size_us = 10_000;
        state.window_set = true;
        state.mode = FunnelMode::STRICT_ONCE.with(FunnelMode::STRICT_DEDUPLICATION);
        state.mode_set = true;
        // 3-step funnel (`limit = 4`): step 1 fills 4 candidates at indices 0..4,
        // then indices 4..6 are non-candidates for step 1, then index 6 is a
        // kept candidate for step 2 that also satisfies step 1.
        state.update(Event::new(0, 0b001), 3);
        for _ in 0..6 {
            state.update(Event::new(100, 0b010), 3);
        }
        state.update(Event::new(100, 0b110), 3);
        // Second step-1 event triggers strict_deduplication stop at level 2.
        assert_eq!(state.clone().finalize(), 2);
        assert_eq!(state.finalize_events(), vec![0, 100]);

        // Without strict_deduplication, a 4-step funnel (`limit = 5`) exercises
        // `apply_non_candidate_span` BOTH before and after a kept candidate of
        // another step (`kept_candidates` loop) while still completing step 4.
        let mut inter = WindowFunnelState::new();
        inter.window_size_us = 10_000;
        inter.window_set = true;
        inter.mode = FunnelMode::STRICT_ONCE;
        inter.mode_set = true;
        inter.update(Event::new(0, 0b0001), 4);
        // 7 events matching step 1 (`0b0010`): indices 0..5 fill `candidates[1]`,
        // indices 5..7 are non-candidates before the kept candidate at index 7.
        for _ in 0..7 {
            inter.update(Event::new(100, 0b0010), 4);
        }
        // Kept candidate for step 2 (`0b0110`) that also matches step 1.
        inter.update(Event::new(100, 0b0110), 4);
        // 7 events matching step 1 and step 3 (`0b1010`): first 5 fill
        // `candidates[3]`, last 2 are trailing non-candidates after `kept_candidates`.
        for _ in 0..7 {
            inter.update(Event::new(100, 0b1010), 4);
        }
        assert_eq!(inter.clone().finalize(), 4);
        assert_eq!(inter.finalize_events(), vec![0, 100, 100, 100]);
    }

    /// Brute force: can steps `lo..hi` each get a distinct event of the
    /// group other than `exclude`?
    fn brute(group: &[Event], lo: usize, hi: usize, exclude: usize) -> bool {
        fn assign(group: &[Event], step: usize, hi: usize, used: &mut Vec<usize>) -> bool {
            if step == hi {
                return true;
            }
            for e in 0..group.len() {
                if !used.contains(&e) && group[e].condition(step) {
                    used.push(e);
                    if assign(group, step + 1, hi, used) {
                        return true;
                    }
                    used.pop();
                }
            }
            false
        }
        assign(group, lo, hi, &mut vec![exclude])
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(5_000))]

        /// Every shortcut and the cached matching agree with brute force,
        /// for every step range and excluded event, queried in an order that
        /// exercises the cache.
        #[test]
        fn distinct_events_exist_matches_brute_force(
            masks in prop::collection::vec(0u32..64, 1..7),
            steps in 1usize..=6,
        ) {
            let group: Vec<Event> = masks.iter().map(|&m| Event::new(0, m)).collect();
            let mut matcher = Matcher::new(&group, steps);
            for exclude in 0..group.len() {
                for lo in 0..=steps {
                    for hi in lo..=steps {
                        prop_assert_eq!(
                            matcher.distinct_events_exist(&group, lo, hi, exclude),
                            brute(&group, lo, hi, exclude),
                            "lo={} hi={} exclude={} masks={:?}", lo, hi, exclude, masks
                        );
                    }
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(400))]

        /// Larger groups than the test above, so that steps have more than
        /// `steps + 1` candidates and the truncation is exercised: the
        /// answers still match brute force.
        #[test]
        fn truncated_candidates_match_brute_force(
            masks in prop::collection::vec(0u32..32, 6..11),
            steps in 1usize..=5,
        ) {
            let group: Vec<Event> = masks.iter().map(|&m| Event::new(0, m)).collect();
            let mut matcher = Matcher::new(&group, steps);
            for exclude in 0..group.len() {
                for lo in 0..=steps {
                    for hi in lo..=steps {
                        prop_assert_eq!(
                            matcher.distinct_events_exist(&group, lo, hi, exclude),
                            brute(&group, lo, hi, exclude),
                            "lo={} hi={} exclude={} masks={:?}", lo, hi, exclude, masks
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn finalize_events_into_reuses_and_clears_buffer() {
        let mut full = WindowFunnelState::new();
        full.window_size_us = 10_000_000;
        full.update(Event::new(1_000_000, 0b001), 3);
        full.update(Event::new(2_000_000, 0b010), 3);
        full.update(Event::new(3_000_000, 0b100), 3);

        let mut empty = WindowFunnelState::new();
        empty.window_size_us = 10_000_000;
        empty.num_conditions = 3;

        let mut partial = WindowFunnelState::new();
        partial.window_size_us = 10_000_000;
        partial.update(Event::new(5_000_000, 0b001), 3);

        let mut buf = Vec::new();
        full.finalize_events_into(&mut buf, true);
        assert_eq!(buf, vec![1_000_000, 2_000_000, 3_000_000]);
        let cap = buf.capacity();

        empty.finalize_events_into(&mut buf, true);
        assert_eq!(buf, Vec::<i64>::new());
        assert_eq!(buf.capacity(), cap);

        partial.finalize_events_into(&mut buf, true);
        assert_eq!(buf, vec![5_000_000]);
        assert_eq!(buf.capacity(), cap);
    }

    #[test]
    fn seen_conditions_short_circuits_and_strict_order_stop_at_invariants() {
        // 1. max_possible == 0: condition 1 never fired -> 0 / [] across modes.
        let mut s0 = WindowFunnelState::new();
        s0.window_size_us = 10_000_000;
        s0.mode = FunnelMode::STRICT_ORDER;
        s0.update(Event::new(20, 0b010), 3);
        s0.update(Event::new(10, 0b100), 3);
        assert_eq!(s0.finalize_ffi(), 0);
        let mut buf = Vec::new();
        s0.finalize_events_into(&mut buf, true);
        assert_eq!(buf, Vec::<i64>::new());

        // 2. max_possible == 1 with >1 event: count is always 1, while
        //    window_funnel_events must still preserve latest-entry / mode rules.
        let mut s1 = WindowFunnelState::new();
        s1.window_size_us = 10_000_000;
        s1.update(Event::new(10, 0b001), 3);
        s1.update(Event::new(50, 0b001), 3);
        assert_eq!(s1.finalize_ffi(), 1);
        s1.finalize_events_into(&mut buf, true);
        assert_eq!(buf, vec![50]);

        // Under strict_order, an unrelated c3 event at t=20 stops the scan
        // before the later c1 at t=50.
        let mut s1_strict = WindowFunnelState::new();
        s1_strict.window_size_us = 10_000_000;
        s1_strict.mode = FunnelMode::STRICT_ORDER;
        s1_strict.update(Event::new(10, 0b001), 3);
        s1_strict.update(Event::new(20, 0b100), 3);
        s1_strict.update(Event::new(50, 0b001), 3);
        assert_eq!(s1_strict.finalize_ffi(), 1);
        s1_strict.finalize_events_into(&mut buf, true);
        assert_eq!(buf, vec![10]);

        // 3. max_possible == 2 with steps == 4 under strict_order: c4 at t=2
        //    must still stop the scan before c2 at t=3 (proving `steps` stays 4
        //    while only `stop_at` is tightened to `max_possible = 2`).
        let mut s2_strict = WindowFunnelState::new();
        s2_strict.window_size_us = 10_000_000;
        s2_strict.mode = FunnelMode::STRICT_ORDER;
        s2_strict.update(Event::new(1, 0b0001), 4);
        s2_strict.update(Event::new(2, 0b1000), 4);
        s2_strict.update(Event::new(3, 0b0010), 4);
        assert_eq!(s2_strict.finalize_ffi(), 1);
        assert_eq!(s2_strict.finalize(), 1);

        // 4. max_possible == 2 with steps == 4 on window_funnel_events: must
        //    NOT stop at the first 2-step chain, so the later entry wins.
        let mut s2_events = WindowFunnelState::new();
        s2_events.window_size_us = 10_000_000;
        s2_events.update(Event::new(1, 0b0001), 4);
        s2_events.update(Event::new(2, 0b0010), 4);
        s2_events.update(Event::new(10, 0b0001), 4);
        s2_events.update(Event::new(11, 0b0010), 4);
        assert_eq!(s2_events.finalize_ffi(), 2);
        s2_events.finalize_events_into(&mut buf, true);
        assert_eq!(buf, vec![10, 11]);

        // 5. Direct mutation of `pub events` bypassing `update()` is still
        //    handled accurately by public `finalize()` / `finalize_events()`.
        let mut direct = WindowFunnelState::new();
        direct.window_size_us = 10_000_000;
        direct.num_conditions = 2;
        direct.events.push(Event::new(100, 0b01));
        direct.events.push(Event::new(200, 0b10));
        assert_eq!(direct.seen_conditions, 0);
        assert_eq!(direct.finalize(), 2);
        assert_eq!(direct.finalize_events(), vec![100, 200]);
    }
}
