// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! Safe views over the raw handles `DuckDB` passes to an aggregate callback.
//!
//! Every aggregate callback receives raw pointers: a data chunk, an array of
//! state pointers, a result vector. Reading them needs `unsafe`, and the
//! callbacks used to wrap whole function bodies in one `unsafe` block. This
//! module is the other way round: each raw handle becomes a small type whose
//! single `unsafe` constructor states what the callback guarantees, and whose
//! methods are safe because they check the one thing the constructor cannot:
//! the row index. The callbacks in the sibling modules are then ordinary safe
//! Rust, with one `unsafe` call per handle.
//!
//! # What `DuckDB` guarantees
//!
//! These hold for every aggregate registered through the C API (checked
//! against `aggregate_function-c.cpp` in `DuckDB` 2.0.0, and by the constant,
//! dictionary and window-frame probes in `tests/extension_load.rs`):
//!
//! - **Inputs are flat.** `CAPIAggregateUpdate` flattens the input chunk, so a
//!   `VARCHAR` literal argument arrives as one string per row, not as a
//!   constant vector. This is load-bearing: in `DuckDB` 2.0.0
//!   `duckdb_vector_get_data` throws a C++ exception on a non-flat vector,
//!   and an exception through these `extern "C"` frames would abort the
//!   process.
//! - **Argument types are the declared ones.** The binder casts each argument
//!   to the parameter type of the overload that was registered, so a column
//!   registered as `BOOLEAN` holds `BOOLEAN` data.
//! - **State pointers are initialised.** Every pointer in a state array was
//!   passed through [`quack_rs::aggregate::FfiState`]'s init callback, and is
//!   destroyed only after the last callback that uses it.
//! - **Combine never merges a state into itself.** [`States::pair`] still
//!   checks this at run time, because `&T` and `&mut T` to one state would be
//!   undefined behaviour.
//!
//! The exception is the known `DuckDB` defect duckdb/duckdb#26109 (see
//! `CLAUDE.md`): three query shapes on `DuckDB` 1.5.6 and earlier pass a state
//! array shorter than the row count. No callback can detect that, and no view
//! can help.

use super::TimestampInputKind;
use crate::common::timestamp::{
    date_days_to_micros, timestamp_ms_to_micros, timestamp_s_to_micros,
};
use libduckdb_sys::{
    duckdb_aggregate_state, duckdb_data_chunk, duckdb_function_info, duckdb_vector,
    duckdb_vector_get_data, idx_t,
};
use quack_rs::aggregate::{AggregateFunctionInfo, AggregateState, FfiState};
use quack_rs::data_chunk::DataChunk;
use quack_rs::interval::DuckInterval;
use quack_rs::vector::complex::ListVector;
use quack_rs::vector::{ListBuilder, VectorReader, VectorWriter};
use std::marker::PhantomData;

/// Converts a `DuckDB` count to `usize`. Chunk sizes and state counts are at
/// most a few thousand, so a value that does not fit is a corrupted call.
fn to_usize(n: idx_t) -> usize {
    usize::try_from(n).expect("DuckDB passed a count that does not fit in usize")
}

// ── Input chunk ──────────────────────────────────────────────────────────

/// The input chunk of an aggregate `update` callback.
pub struct Chunk {
    inner: DataChunk,
    rows: usize,
    cols: usize,
}

impl Chunk {
    /// Wraps the input chunk of the running `update` callback.
    ///
    /// # Safety
    ///
    /// `raw` must be the chunk `DuckDB` passed to the callback that is
    /// running, and neither the `Chunk` nor any column taken from it may be
    /// used after that callback returns.
    pub unsafe fn from_raw(raw: duckdb_data_chunk) -> Self {
        assert!(!raw.is_null(), "DuckDB passed a null input chunk");
        // SAFETY: `raw` is a live chunk (this function's contract).
        let inner = unsafe { DataChunk::from_raw(raw) };
        let rows = inner.size();
        let cols = inner.column_count();
        Self { inner, rows, cols }
    }

    /// Number of rows in the chunk.
    pub const fn rows(&self) -> usize {
        self.rows
    }

    /// Number of columns in the chunk.
    pub const fn cols(&self) -> usize {
        self.cols
    }

    fn check_col(&self, col: usize) {
        assert!(
            col < self.cols,
            "column {col} out of range for a chunk of {} columns",
            self.cols
        );
    }

    fn vector(&self, col: usize) -> duckdb_vector {
        self.check_col(col);
        // SAFETY: the chunk is live (`from_raw`'s contract) and `col` is in
        // range (checked above).
        unsafe { self.inner.vector(col) }
    }

    fn reader(&self, col: usize) -> VectorReader {
        self.check_col(col);
        // SAFETY: the chunk is live (`from_raw`'s contract) and `col` is in
        // range (checked above).
        unsafe { self.inner.reader(col) }
    }

    /// Column `col` as `BOOLEAN`.
    ///
    /// # Safety
    ///
    /// Column `col` of this chunk must be a `BOOLEAN` column. `DuckDB` casts
    /// arguments to the registered parameter types, so this holds for the
    /// columns an overload declares as `BOOLEAN`.
    pub unsafe fn bools(&self, col: usize) -> Bools {
        Bools(self.reader(col))
    }

    /// Column `col` as `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`,
    /// `TIMESTAMPTZ_NS`, `TIMESTAMP_S`, or `TIMESTAMP_MS` (all stored as flat
    /// `i64` ticks since the Unix epoch).
    ///
    /// # Safety
    ///
    /// Column `col` of this chunk must be an `i64`-backed timestamp column.
    pub unsafe fn timestamps(&self, col: usize) -> Timestamps {
        Timestamps(self.reader(col))
    }

    /// Column `col` as `DATE` (stored as flat `i32` days since 1970-01-01).
    ///
    /// # Safety
    ///
    /// Column `col` of this chunk must be a `DATE` column.
    pub unsafe fn dates(&self, col: usize) -> Dates {
        Dates(self.reader(col))
    }

    /// Column `col` wrapped according to its registered [`TimestampInputKind`].
    ///
    /// # Safety
    ///
    /// Column `col` of this chunk must match `kind`'s physical type (`i32` for
    /// [`TimestampInputKind::Date`], `i64` for all other variants).
    pub unsafe fn timestamp_column(&self, col: usize, kind: TimestampInputKind) -> TimestampColumn {
        match kind {
            TimestampInputKind::Micros | TimestampInputKind::Nanos => {
                // SAFETY: forwarded from caller's contract.
                TimestampColumn::Raw(unsafe { self.timestamps(col) })
            }
            TimestampInputKind::Date => {
                // SAFETY: forwarded from caller's contract.
                TimestampColumn::Date(unsafe { self.dates(col) })
            }
            TimestampInputKind::Seconds => {
                // SAFETY: forwarded from caller's contract.
                TimestampColumn::Seconds(unsafe { self.timestamps(col) })
            }
            TimestampInputKind::Millis => {
                // SAFETY: forwarded from caller's contract.
                TimestampColumn::Millis(unsafe { self.timestamps(col) })
            }
        }
    }

    /// Column `col` as `INTERVAL`.
    ///
    /// # Safety
    ///
    /// Column `col` of this chunk must be an `INTERVAL` column.
    pub unsafe fn intervals(&self, col: usize) -> Intervals {
        Intervals(self.reader(col))
    }

    /// Column `col` as `VARCHAR`.
    ///
    /// # Safety
    ///
    /// Column `col` of this chunk must be a `VARCHAR` column.
    pub unsafe fn varchars(&self, col: usize) -> Varchars {
        let reader = self.reader(col);
        let vector = self.vector(col);
        // SAFETY: `vector` is a live `VARCHAR` vector (this function's
        // contract); its data buffer holds one 16-byte `duckdb_string_t` per
        // row. Stored as `*const u8` so `Varchars::slot` only reads
        // initialized bytes (avoiding 32-bit padding UB).
        let slots = unsafe { duckdb_vector_get_data(vector) }.cast::<u8>();
        Varchars { reader, slots }
    }

    /// Columns `range` as `BOOLEAN` (the trailing condition arguments).
    ///
    /// Stored inline in a [`smallvec::SmallVec`] for up to 32 conditions
    /// (every registered overload), avoiding a per-chunk heap allocation.
    ///
    /// # Safety
    ///
    /// Every column in `range` must be a `BOOLEAN` column.
    pub unsafe fn bool_range(
        &self,
        range: std::ops::Range<usize>,
    ) -> smallvec::SmallVec<[Bools; 32]> {
        // SAFETY: forwarded from this function's contract.
        range.map(|col| unsafe { self.bools(col) }).collect()
    }
}

/// The failed-bounds-check path, kept out of line so the check itself stays a
/// compare and a rarely taken branch in the per-row loops.
#[cold]
#[inline(never)]
fn out_of_range(i: usize, rows: usize) -> ! {
    // A failed check is a bug in the calling loop, never user input, so it
    // panics (the callback macros turn a panic into a SQL error).
    panic!("row {i} out of range for a vector of {rows} rows")
}

#[inline]
fn check(reader: &VectorReader, i: usize) {
    if !reader.contains(i) {
        out_of_range(i, reader.row_count());
    }
}

#[inline]
fn is_valid(reader: &VectorReader, i: usize) -> bool {
    check(reader, i);
    // SAFETY: `i < row_count` (checked above).
    unsafe { reader.is_valid(i) }
}

/// Returns `true` if every bit `0..row_count` in the 64-bit validity bitmap
/// `words` is set (every row is non-`NULL`).
#[inline]
fn all_bits_valid(words: &[u64], row_count: usize) -> bool {
    let full_words = row_count / 64;
    let rem_bits = row_count % 64;
    if !words[..full_words].iter().all(|&w| w == u64::MAX) {
        return false;
    }
    if rem_bits != 0 {
        let tail_mask = (1u64 << rem_bits) - 1;
        if (words[full_words] & tail_mask) != tail_mask {
            return false;
        }
    }
    true
}

/// Bitmask of rows inside `start..end` that belong to 64-row validity word
/// `word_idx` (`word_idx * 64 .. (word_idx + 1) * 64`).
///
/// Caller guarantees `start < end` and `word_idx` overlaps `start..end`.
#[inline]
fn word_range_mask(word_idx: usize, start: usize, end: usize) -> u64 {
    let word_start = word_idx * 64;
    let lo = start.saturating_sub(word_start);
    let hi = (end - word_start).min(64);
    let hi_mask = u64::MAX >> (64 - hi);
    let lo_mask = u64::MAX << lo;
    hi_mask & lo_mask
}

/// Returns `true` when every row of `reader` is valid — either because no
/// validity bitmap is attached or because every active bit in
/// [`VectorReader::validity_words`] is `1`.
#[inline]
fn reader_all_valid(reader: &VectorReader) -> bool {
    // SAFETY: `reader` borrows a live vector for the duration of this chunk.
    let words = unsafe { reader.validity_words() };
    words.is_none_or(|w| all_bits_valid(w, reader.row_count()))
}

/// A `BOOLEAN` input column.
pub struct Bools(VectorReader);

impl Bools {
    /// Raw byte view (`!= 0` means `true`) when every row is non-`NULL`
    /// (including when a validity bitmap is present with all bits set).
    ///
    /// Reads `u8` (never `bool`) to uphold Pitfall L5 while skipping per-row
    /// bounds and validity checks on the common non-null path.
    #[inline]
    pub fn as_u8_slice_if_all_valid(&self) -> Option<&[u8]> {
        if !reader_all_valid(&self.0) {
            return None;
        }
        // SAFETY: the column is registered as `BOOLEAN` (1 byte per row) and
        // `reader_all_valid` guarantees every row's byte is initialized;
        // reading as `u8` satisfies `VectorReader::as_slice`'s Pitfall L5
        // requirement.
        Some(unsafe { self.0.as_slice::<u8>() })
    }

    /// Returns `true` if any non-`NULL` row in `range` is `TRUE`.
    ///
    /// Uses word-level validity bitmaps ([`VectorReader::validity_words`]) to
    /// skip all-`NULL` 64-row words in one branch and only read `BOOLEAN`
    /// bytes at guaranteed-valid rows (upholding Pitfall L5 and never reading
    /// uninitialized bytes behind `NULL` slots).
    #[inline]
    pub fn any_true_in(&self, range: std::ops::Range<usize>) -> bool {
        if range.is_empty() {
            return false;
        }
        assert!(
            range.end <= self.0.row_count(),
            "range {range:?} out of range for a vector of {} rows",
            self.0.row_count()
        );
        // SAFETY: `self.0` borrows a live vector for the duration of this chunk.
        match unsafe { self.0.validity_words() } {
            None => {
                // SAFETY: all rows are non-NULL; reading `BOOLEAN` as `u8`
                // satisfies Pitfall L5.
                let slice = unsafe { self.0.as_slice::<u8>() };
                slice[range].iter().any(|&b| b != 0)
            }
            Some(words) => {
                let first_word = range.start / 64;
                let last_word = (range.end - 1) / 64;
                for (offset, &word) in words[first_word..=last_word].iter().enumerate() {
                    let word_idx = first_word + offset;
                    let mut valid = word & word_range_mask(word_idx, range.start, range.end);
                    while valid != 0 {
                        let bit = valid.trailing_zeros() as usize;
                        let row = word_idx * 64 + bit;
                        // SAFETY: `row` lies in `range <= row_count` and its
                        // validity bit in `words` is set (non-NULL).
                        if unsafe { self.0.read_bool(row) } {
                            return true;
                        }
                        valid &= valid - 1;
                    }
                }
                false
            }
        }
    }

    /// The value at row `i`, or `None` for `NULL`.
    #[inline]
    pub fn get(&self, i: usize) -> Option<bool> {
        if !is_valid(&self.0, i) {
            return None;
        }
        // SAFETY: `i` is in range and row `i` is non-NULL (checked above);
        // the column is `BOOLEAN` (constructor contract).
        Some(unsafe { self.0.read_bool(i) })
    }

    /// Whether row `i` is `TRUE`; `NULL` counts as `FALSE`.
    #[inline]
    pub fn is_true(&self, i: usize) -> bool {
        self.get(i) == Some(true)
    }
}

/// A `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `TIMESTAMPTZ_NS`,
/// `TIMESTAMP_S`, or `TIMESTAMP_MS` input column (all stored as flat `i64`
/// ticks since the Unix epoch).
pub struct Timestamps(VectorReader);

impl Timestamps {
    /// Bulk slice of `i64` timestamps when every row is non-`NULL` (including
    /// when a validity bitmap is present with all active bits set).
    #[inline]
    pub fn as_slice_if_all_valid(&self) -> Option<&[i64]> {
        if !reader_all_valid(&self.0) {
            return None;
        }
        // SAFETY: flat `TIMESTAMP`/`TIMESTAMPTZ`/`TIMESTAMP_NS`/`TIMESTAMPTZ_NS`/
        // `TIMESTAMP_S`/`TIMESTAMP_MS` vectors store aligned `i64` values, and
        // `reader_all_valid` guarantees every slot is initialized.
        Some(unsafe { self.0.as_slice::<i64>() })
    }

    /// Timestamp ticks since the Unix epoch at row `i`, or `None` for `NULL`.
    #[inline]
    pub fn get(&self, i: usize) -> Option<i64> {
        if !is_valid(&self.0, i) {
            return None;
        }
        // SAFETY: `i` is in range and row `i` is non-NULL (checked above);
        // the column holds int64 timestamps (constructor contract).
        Some(unsafe { self.0.read_i64(i) })
    }
}

/// A `DATE` input column (stored as flat `i32` days since 1970-01-01).
pub struct Dates(VectorReader);

impl Dates {
    /// Days since 1970-01-01 at row `i`, or `None` for `NULL`.
    #[inline]
    pub fn get(&self, i: usize) -> Option<i32> {
        if !is_valid(&self.0, i) {
            return None;
        }
        // SAFETY: `i` is in range and row `i` is non-NULL (checked above);
        // the column holds `DATE` (`i32`) values (constructor contract).
        Some(unsafe { self.0.read_date(i) })
    }
}

/// Unified view over any registered timestamp-like input column.
///
/// `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, and `TIMESTAMPTZ_NS` keep their
/// zero-overhead `&[i64]` fast path via [`Self::as_raw_slice_if_all_valid`];
/// `DATE`, `TIMESTAMP_S`, and `TIMESTAMP_MS` convert checked, infinity-preserving
/// values to `i64` microseconds on the fly via [`Self::try_get`].
pub enum TimestampColumn {
    /// `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, or `TIMESTAMPTZ_NS`.
    Raw(Timestamps),
    /// `DATE` (`i32` days -> `i64` microseconds).
    Date(Dates),
    /// `TIMESTAMP_S` (`i64` seconds -> `i64` microseconds).
    Seconds(Timestamps),
    /// `TIMESTAMP_MS` (`i64` milliseconds -> `i64` microseconds).
    Millis(Timestamps),
}

impl TimestampColumn {
    /// Zero-copy `&[i64]` slice when the column holds raw microsecond or
    /// nanosecond ticks and every row is non-`NULL`. Returns `None` for
    /// converted types (`DATE`, `TIMESTAMP_S`, `TIMESTAMP_MS`) or nullable rows.
    #[inline]
    pub fn as_raw_slice_if_all_valid(&self) -> Option<&[i64]> {
        match self {
            Self::Raw(ts) => ts.as_slice_if_all_valid(),
            Self::Date(_) | Self::Seconds(_) | Self::Millis(_) => None,
        }
    }

    /// Reads row `i` as `i64` ticks (microseconds for all types except
    /// `TIMESTAMP_NS`/`TIMESTAMPTZ_NS`, which return nanoseconds), or `Ok(None)`
    /// for `NULL`. Returns `Err(type_name)` if a finite `DATE`, `TIMESTAMP_S`,
    /// or `TIMESTAMP_MS` value overflows `i64` microseconds.
    #[inline]
    pub fn try_get(&self, i: usize) -> Result<Option<i64>, &'static str> {
        match self {
            Self::Raw(ts) => Ok(ts.get(i)),
            Self::Date(dates) => dates
                .get(i)
                .map(|days| date_days_to_micros(days).ok_or("DATE"))
                .transpose(),
            Self::Seconds(ts) => ts
                .get(i)
                .map(|secs| timestamp_s_to_micros(secs).ok_or("TIMESTAMP_S"))
                .transpose(),
            Self::Millis(ts) => ts
                .get(i)
                .map(|ms| timestamp_ms_to_micros(ms).ok_or("TIMESTAMP_MS"))
                .transpose(),
        }
    }
}

/// An `INTERVAL` input column.
pub struct Intervals(VectorReader);

impl Intervals {
    /// Bulk slice of [`DuckInterval`] values when every row is non-`NULL`.
    #[inline]
    pub fn as_slice_if_all_valid(&self) -> Option<&[DuckInterval]> {
        if !reader_all_valid(&self.0) {
            return None;
        }
        // SAFETY: flat `INTERVAL` vectors store aligned 16-byte `duckdb_interval`
        // structs matching `#[repr(C)] DuckInterval`, and `reader_all_valid`
        // guarantees every slot is initialized.
        Some(unsafe { self.0.as_slice::<DuckInterval>() })
    }

    /// If every row is non-`NULL` and carries the exact same raw
    /// `(months, days, micros)` value (the common case for SQL `INTERVAL`
    /// literals), returns that interval. Returns `None` for empty columns,
    /// nullable columns, or columns whose rows differ.
    #[inline]
    pub fn uniform_interval(&self) -> Option<DuckInterval> {
        let slice = self.as_slice_if_all_valid()?;
        let (&first, rest) = slice.split_first()?;
        rest.iter().all(|&iv| iv == first).then_some(first)
    }

    /// Whether every row in this column is non-`NULL` (no validity bitmap, or
    /// all active bits set in [`VectorReader::validity_words`]).
    #[inline]
    pub fn all_valid(&self) -> bool {
        reader_all_valid(&self.0)
    }

    /// Whether row `i` is non-`NULL`.
    #[inline]
    pub fn is_valid(&self, i: usize) -> bool {
        is_valid(&self.0, i)
    }

    /// The interval at row `i`, or `None` for `NULL`.
    #[inline]
    pub fn get(&self, i: usize) -> Option<DuckInterval> {
        if !is_valid(&self.0, i) {
            return None;
        }
        // SAFETY: `i` is in range and row `i` is non-NULL (checked above);
        // the column is `INTERVAL` (constructor contract).
        Some(unsafe { self.0.read_interval(i) })
    }
}

/// Returns the number of initialized bytes in a non-`NULL` 16-byte
/// `duckdb_string_t` slot with length `len`.
#[inline]
fn string_slot_init_len(len: u32) -> usize {
    if len <= 12 {
        4 + usize::try_from(len).unwrap_or(0)
    } else {
        8 + core::mem::size_of::<*const u8>()
    }
}

/// Copies only the initialized bytes of one 16-byte `duckdb_string_t` slot
/// into a zero-initialized `[u8; 16]`.
///
/// For inline strings (`len <= 12`), only `4 + len` bytes are guaranteed to be
/// initialized. For pointer-format strings (`len > 12`), only
/// `8 + size_of::<*const u8>()` bytes are initialized (on 32-bit `wasm32`,
/// bytes 12..16 are uninitialized padding in `duckdb_string_t`).
///
/// # Safety
///
/// `base` must be non-null and point to a live, non-NULL 16-byte
/// `duckdb_string_t` slot whose length field and active payload are
/// initialized.
#[inline]
unsafe fn read_string_slot(base: *const u8) -> [u8; 16] {
    // SAFETY: caller guarantees bytes 0..4 hold the native-endian `u32` length.
    let len = unsafe { core::ptr::read_unaligned(base.cast::<u32>()) };
    let init_len = string_slot_init_len(len);
    let mut out = [0u8; 16];
    // SAFETY: `init_len <= 16` (`4 + 12 == 16`, `8 + 8 == 16` on 64-bit,
    // `8 + 4 == 12` on 32-bit), `base` is readable for `init_len` initialized
    // bytes per caller's contract, and `out` is a distinct stack buffer.
    unsafe { core::ptr::copy_nonoverlapping(base, out.as_mut_ptr(), init_len) };
    out
}

/// Returns `true` if the live, non-`NULL` `duckdb_string_t` slot at `base`
/// has length `first_len` and identical initialized bytes to `first`.
///
/// # Safety
///
/// - `base` must be non-null and point to a live, non-`NULL` 16-byte
///   `duckdb_string_t` slot whose length field and active payload are
///   initialized.
/// - `first.len()` must equal `string_slot_init_len(first_len)` (`<= 16`).
#[inline]
unsafe fn slot_matches_prefix(base: *const u8, first_len: u32, first: &[u8]) -> bool {
    // SAFETY: caller guarantees bytes 0..4 hold the native-endian `u32` length.
    let len = unsafe { core::ptr::read_unaligned(base.cast::<u32>()) };
    if len != first_len {
        return false;
    }
    // SAFETY: `len == first_len`, so `first.len() == string_slot_init_len(len)`
    // bytes starting at `base` are initialized and readable per caller's contract.
    let bytes = unsafe { core::slice::from_raw_parts(base, first.len()) };
    bytes == first
}

/// Pre-validated view over a non-`NULL` `VARCHAR` column, skipping per-row
/// validity bitmap checks.
pub struct ValidVarchars<'a>(&'a VectorReader);

impl ValidVarchars<'_> {
    /// The string at row `i`, returning `Err` if the underlying bytes are not
    /// valid UTF-8.
    #[inline]
    pub fn try_get(&self, i: usize) -> Result<&str, core::str::Utf8Error> {
        check(self.0, i);
        // SAFETY: `i` is in range (checked above), `as_all_valid` verified
        // every row is non-NULL, and the column is `VARCHAR` (constructor contract).
        unsafe { self.0.try_read_str(i) }
    }
}

/// A `VARCHAR` input column.
pub struct Varchars {
    reader: VectorReader,
    /// Base pointer to the column's 16-byte `duckdb_string_t` array, for
    /// [`Varchars::slot`].
    slots: *const u8,
}

impl Varchars {
    /// Whether every row in this column is non-`NULL`.
    #[inline]
    pub fn all_valid(&self) -> bool {
        reader_all_valid(&self.reader)
    }

    /// Returns a [`ValidVarchars`] view when every row is non-`NULL`, allowing
    /// per-row reads without validity checks.
    #[inline]
    pub fn as_all_valid(&self) -> Option<ValidVarchars<'_>> {
        self.all_valid().then_some(ValidVarchars(&self.reader))
    }

    /// If every row in this column is non-`NULL` and shares the exact same
    /// normalized 16-byte `duckdb_string_t` slot (the common case for SQL
    /// string literals), returns that slot. Returns `None` for empty columns,
    /// columns with any `NULL`, or columns whose slots differ.
    #[inline]
    pub fn uniform_slot(&self) -> Option<[u8; 16]> {
        let rows = self.reader.row_count();
        if rows == 0 || self.slots.is_null() || !reader_all_valid(&self.reader) {
            return None;
        }
        // SAFETY: `self.slots` is non-null and row 0 is in bounds and non-NULL.
        let first_len = unsafe { core::ptr::read_unaligned(self.slots.cast::<u32>()) };
        let init_len = string_slot_init_len(first_len);
        // SAFETY: row 0 is non-NULL and readable.
        let first = unsafe { read_string_slot(self.slots) };
        let first_prefix = &first[..init_len];
        for i in 1..rows {
            let byte_offset = i
                .checked_mul(16)
                .expect("VARCHAR slot byte offset overflow");
            // SAFETY: `i < rows` and `self.slots` holds one 16-byte slot per row.
            let base = unsafe { self.slots.add(byte_offset) };
            // SAFETY: row `i` is non-NULL (`reader_all_valid`) and
            // `first_prefix.len()` equals `string_slot_init_len(first_len)`.
            if !unsafe { slot_matches_prefix(base, first_len, first_prefix) } {
                return None;
            }
        }
        Some(first)
    }

    /// The string at row `i`, or `None` for `NULL`, returning `Err` if the
    /// underlying bytes are not valid UTF-8.
    #[inline]
    pub fn try_get(&self, i: usize) -> Result<Option<&str>, core::str::Utf8Error> {
        if !is_valid(&self.reader, i) {
            return Ok(None);
        }
        // SAFETY: `i` is in range and row `i` is non-NULL (checked above);
        // the column is `VARCHAR` (constructor contract), and a non-NULL
        // string's bytes live as long as the chunk, which outlives `&self`.
        unsafe { self.reader.try_read_str(i) }.map(Some)
    }

    /// The normalized 16-byte `duckdb_string_t` slot of row `i`, or `None` for
    /// `NULL`: the length plus either the inline bytes (zero-padded to 16) or
    /// the prefix and pointer (zero-padded on 32-bit targets).
    ///
    /// Within one chunk, equal slots imply equal strings, because equal
    /// slots have equal lengths and equal bytes or point at the same bytes.
    /// Unequal slots prove nothing, so callers compare the strings next.
    /// Slots must not be compared across chunks: a pointer can be reused.
    /// A `NULL` row's slot may hold stale or uninitialised bytes, so it is
    /// never read.
    #[inline]
    pub fn slot(&self, i: usize) -> Option<[u8; 16]> {
        if !is_valid(&self.reader, i) || self.slots.is_null() {
            return None;
        }
        let byte_offset = i
            .checked_mul(16)
            .expect("VARCHAR slot byte offset overflow");
        // SAFETY: `slots` is the non-null data buffer of a live `VARCHAR`
        // vector with one 16-byte slot per row, and `i < row_count` (checked
        // above), so `byte_offset` lies inside the buffer.
        let base = unsafe { self.slots.add(byte_offset) };
        // SAFETY: row `i` is non-NULL (checked above), so the slot's length
        // and active payload bytes are initialized.
        Some(unsafe { read_string_slot(base) })
    }
}

/// Pre-resolved non-null byte slices for a chunk's `BOOLEAN` condition
/// columns, avoiding per-row validity checks on the common non-null path.
pub struct FastConditions<'a> {
    slices: smallvec::SmallVec<[&'a [u8]; 32]>,
}

impl<'a> FastConditions<'a> {
    /// Returns `Some` when every condition column in `conditions` has no
    /// validity mask (all rows non-`NULL`).
    #[inline]
    pub fn try_new(conditions: &'a [Bools]) -> Option<Self> {
        let mut slices = smallvec::SmallVec::new();
        for c in conditions.iter().take(u32::BITS as usize) {
            slices.push(c.as_u8_slice_if_all_valid()?);
        }
        Some(Self { slices })
    }

    /// Packs the true conditions at `row` into a bitmask without validity checks.
    #[inline]
    pub fn mask(&self, row: usize) -> u32 {
        let mut mask = 0u32;
        for (bit, slice) in self.slices.iter().enumerate() {
            mask |= u32::from(slice[row] != 0) << bit;
        }
        mask
    }
}

/// Per-column resolved view of a `BOOLEAN` condition column for
/// [`ConditionCols`].
enum BoolCol<'a> {
    /// Every row in this column is non-`NULL`.
    AllValid(&'a [u8]),
    /// Some rows are `NULL`; validity is checked word-level via `words`.
    Nullable {
        reader: &'a VectorReader,
        words: &'a [u64],
    },
}

/// Condition columns pre-resolved once per chunk via
/// [`VectorReader::validity_words`].
///
/// Even when one condition column contains `NULL`s (so [`FastConditions`]
/// cannot be used), every non-null sibling column still reads directly from
/// `&[u8]`, and nullable columns check their pre-fetched `&[u64]` validity
/// words with a single shared bounds check per row.
pub struct ConditionCols<'a> {
    cols: smallvec::SmallVec<[BoolCol<'a>; 32]>,
    rows: usize,
}

impl<'a> ConditionCols<'a> {
    /// Builds a pre-resolved view of up to 32 `BOOLEAN` condition columns.
    #[inline]
    pub fn new(conditions: &'a [Bools], rows: usize) -> Self {
        debug_assert!(
            conditions.len() <= u32::BITS as usize,
            "{} conditions do not fit a 32-bit mask",
            conditions.len()
        );
        let mut cols = smallvec::SmallVec::new();
        for c in conditions.iter().take(u32::BITS as usize) {
            assert_eq!(c.0.row_count(), rows, "condition column row count mismatch");
            // SAFETY: `c.0` borrows a live vector for `'a`.
            match unsafe { c.0.validity_words() } {
                Some(words) if !all_bits_valid(words, rows) => {
                    cols.push(BoolCol::Nullable {
                        reader: &c.0,
                        words,
                    });
                }
                _ => {
                    // SAFETY: column is registered as `BOOLEAN` and every row
                    // is valid (`None` or all bits set); reading as `u8`
                    // satisfies Pitfall L5.
                    cols.push(BoolCol::AllValid(unsafe { c.0.as_slice::<u8>() }));
                }
            }
        }
        Self { cols, rows }
    }

    /// Packs the true conditions at `row` into a bitmask (`NULL` counts as
    /// `false`).
    #[inline]
    pub fn mask(&self, row: usize) -> u32 {
        if row >= self.rows {
            out_of_range(row, self.rows);
        }
        let word = row >> 6;
        let bit_mask = 1u64 << (row & 63);
        let mut mask = 0u32;
        for (bit, col) in self.cols.iter().enumerate() {
            let is_true = match col {
                BoolCol::AllValid(slice) => slice[row] != 0,
                BoolCol::Nullable { reader, words } => {
                    // SAFETY: `row < self.rows == reader.row_count()` (checked
                    // once above) and the validity bit in `words` is set.
                    (words[word] & bit_mask) != 0 && unsafe { reader.read_bool(row) }
                }
            };
            mask |= u32::from(is_true) << bit;
        }
        mask
    }
}

// ── Aggregate states ─────────────────────────────────────────────────────

/// An array of aggregate state pointers, one per row (update, finalize) or
/// one per merge (combine).
pub struct States<T: AggregateState> {
    ptr: *const duckdb_aggregate_state,
    len: usize,
    _state: PhantomData<T>,
}

impl<T: AggregateState> States<T> {
    /// Wraps the state array of the running callback.
    ///
    /// # Safety
    ///
    /// `ptr` must point to `len` non-null state pointers that `DuckDB` passed
    /// to the callback that is running, each created by `FfiState::<T>`'s init
    /// callback (every overload registers it through `ffi_state::<T>()`), and
    /// the `States` must not be used after the callback returns.
    pub unsafe fn from_raw(ptr: *mut duckdb_aggregate_state, len: idx_t) -> Self {
        let len = to_usize(len);
        assert!(
            len == 0 || !ptr.is_null(),
            "DuckDB passed a null state array with non-zero length {len}"
        );
        Self {
            ptr: ptr.cast_const(),
            len,
            _state: PhantomData,
        }
    }

    /// Number of state pointers.
    pub const fn count(&self) -> usize {
        self.len
    }

    /// The pointer at index `i`. Two indices holding equal handles are the
    /// same state.
    #[inline]
    fn handle(&self, i: usize) -> duckdb_aggregate_state {
        assert!(i < self.len, "state {i} out of range of {}", self.len);
        let slot = self.ptr.wrapping_add(i);
        // SAFETY: `ptr` points to `len` pointers (constructor contract) and
        // `i < len` (asserted above), so `wrapping_add` stayed inside the
        // array.
        unsafe { *slot }
    }

    /// The state at index `i`, or `None` if the slot holds no `T` (its
    /// `Default` panicked, and `DuckDB` is about to fail the query).
    #[inline]
    pub fn get(&self, i: usize) -> Option<&T> {
        let handle = self.handle(i);
        // SAFETY: the pointer is an initialised `FfiState<T>` (constructor
        // contract, which includes non-null). The returned borrow is tied to
        // `&self`, and no `&mut` to this array's states exists while it lives.
        unsafe { FfiState::<T>::with_state(handle) }
    }

    /// The state at index `i` as a mutable reference, or `None` if the slot
    /// holds no `T`, as for [`States::get`]. Rows of one group repeat a pointer, so the borrow is
    /// tied to `&mut self`: two references to one state cannot coexist.
    // `&mut self` is the point: it stops two `&mut T` to one state coexisting.
    #[allow(
        clippy::needless_pass_by_ref_mut,
        reason = "exclusive &mut self borrow prevents aliasing two &mut T to the same state"
    )]
    #[inline]
    pub fn get_mut(&mut self, i: usize) -> Option<&mut T> {
        let handle = self.handle(i);
        // SAFETY: the pointer is an initialised `FfiState<T>` (constructor
        // contract, which includes non-null), and `&mut self` makes this the
        // only live reference obtained through this array.
        unsafe { FfiState::<T>::with_state_mut(handle) }
    }

    /// The end of the run of rows that start at `start` and share one state:
    /// `DuckDB` hands consecutive rows of a group the same pointer, so with
    /// one large group the whole chunk is a single run.
    #[inline]
    pub fn run_end(&self, start: usize) -> usize {
        let handle = self.handle(start);
        let mut end = start + 1;
        while end < self.len && self.handle(end) == handle {
            end += 1;
        }
        end
    }

    /// Source `i` and target `i` of a combine: a shared reference to the
    /// source and a mutable one to the target.
    ///
    /// # Panics
    ///
    /// If both pointers are the same state, which `DuckDB` never does and
    /// which would make the two references alias.
    // `&mut Self` for the target ties the returned `&mut T` to a unique borrow.
    #[allow(
        clippy::needless_pass_by_ref_mut,
        reason = "exclusive &mut Self borrow ties the returned &mut T to a unique borrow"
    )]
    pub fn pair<'a>(
        source: &'a Self,
        target: &'a mut Self,
        i: usize,
    ) -> Option<(&'a T, &'a mut T)> {
        let (src, tgt) = (source.handle(i), target.handle(i));
        assert!(src != tgt, "DuckDB combined a state into itself");
        // SAFETY: both pointers are initialised `FfiState<T>`s (constructor
        // contract, which includes non-null) and are distinct (asserted above), so the
        // shared and mutable references do not alias. Their lifetimes are
        // tied to the borrows of the two arrays.
        let src = unsafe { FfiState::<T>::with_state(src) }?;
        // SAFETY: as above; `target` is borrowed mutably for `'a`.
        let tgt = unsafe { FfiState::<T>::with_state_mut(tgt) }?;
        Some((src, tgt))
    }
}

// ── Result vectors ───────────────────────────────────────────────────────

/// Marker for a `BOOLEAN` result vector.
pub struct BoolKind;
/// Marker for an `INTEGER` result vector.
pub struct I32Kind;
/// Marker for a `BIGINT` result vector.
pub struct I64Kind;
/// Marker for a `VARCHAR` result vector.
pub struct VarcharKind;
/// Marker for a `LIST(BOOLEAN)` result vector.
pub struct BoolListKind;
/// Marker for a `LIST(TIMESTAMP | TIMESTAMPTZ | TIMESTAMP_NS | TIMESTAMPTZ_NS)`
/// result vector (all stored as `i64` ticks in the child vector).
pub struct TimestampListKind;

/// The result vector of a finalize callback, which writes `count` rows
/// starting at `offset`. `K` is the vector's type, so only writes that fit it
/// compile.
pub struct Output<K> {
    writer: VectorWriter,
    offset: usize,
    count: usize,
    _kind: PhantomData<K>,
}

impl<K> Output<K> {
    /// Wraps the result vector of the running `finalize` callback.
    ///
    /// # Safety
    ///
    /// `raw` must be the result vector `DuckDB` passed to the callback that is
    /// running, with room for `offset + count` rows and of the type that `K`
    /// names (the overload's registered return type), and the `Output` must
    /// not be used after the callback returns.
    pub unsafe fn from_raw(raw: duckdb_vector, count: idx_t, offset: idx_t) -> Self {
        let count = to_usize(count);
        let offset = to_usize(offset);
        assert!(!raw.is_null(), "DuckDB passed a null result vector");
        // SAFETY: `raw` is a live result vector (this function's contract).
        let writer = unsafe { VectorWriter::new(raw) };
        Self {
            writer,
            offset,
            count,
            _kind: PhantomData,
        }
    }

    /// Number of rows to write.
    pub const fn count(&self) -> usize {
        self.count
    }

    fn idx(&self, i: usize) -> usize {
        assert!(
            i < self.count,
            "result row {i} out of range of {}",
            self.count
        );
        self.offset
            .checked_add(i)
            .expect("result row index overflow")
    }

    /// Sets result row `i` to `NULL`.
    pub fn set_null(&mut self, i: usize) {
        let idx = self.idx(i);
        // SAFETY: `idx < offset + count`, which the vector has room for
        // (constructor contract).
        unsafe { self.writer.set_null(idx) };
    }
}

impl Output<BoolKind> {
    /// Writes `value` to result row `i`.
    pub fn write(&mut self, i: usize, value: bool) {
        let idx = self.idx(i);
        // SAFETY: `idx` is in range and the vector is `BOOLEAN` (constructor
        // contract).
        unsafe { self.writer.write_bool(idx, value) };
    }
}

impl Output<I32Kind> {
    /// Writes `value` to result row `i`.
    pub fn write(&mut self, i: usize, value: i32) {
        let idx = self.idx(i);
        // SAFETY: `idx` is in range and the vector is `INTEGER` (constructor
        // contract).
        unsafe { self.writer.write_i32(idx, value) };
    }
}

impl Output<I64Kind> {
    /// Writes `value` to result row `i`.
    pub fn write(&mut self, i: usize, value: i64) {
        let idx = self.idx(i);
        // SAFETY: `idx` is in range and the vector is `BIGINT` (constructor
        // contract).
        unsafe { self.writer.write_i64(idx, value) };
    }
}

impl Output<VarcharKind> {
    /// Writes `value` to result row `i`. `DuckDB` copies the bytes, so
    /// strings of any length work.
    pub fn write(&mut self, i: usize, value: &str) {
        let idx = self.idx(i);
        // SAFETY: `idx` is in range and the vector is `VARCHAR` (constructor
        // contract); `write_varchar` passes the length, so no NUL terminator
        // is needed.
        unsafe { self.writer.write_varchar(idx, value) };
    }
}

/// The largest list child size this module will ask `DuckDB` to reserve.
/// `duckdb_list_vector_reserve` throws a C++ exception above `DuckDB`'s
/// `MAX_VECTOR_SIZE`, and unwinding that through Rust frames is undefined
/// behaviour; [`ListBuilder::with_element_limit`] caps the reservation here
/// and surfaces overflow cleanly through [`ListOutput::finish`].
const MAX_LIST_CHILD: usize = 1 << 28;

/// Result vector of a `finalize` callback returning `LIST(T)`, backed by
/// `quack-rs`'s [`ListBuilder`] for checked capacity limits, geometric child
/// growth, cached child writer, and empty-list fast path.
pub struct ListOutput<K> {
    raw: duckdb_vector,
    parent_writer: VectorWriter,
    builder: ListBuilder,
    offset: usize,
    count: usize,
    _kind: PhantomData<K>,
}

impl<K> ListOutput<K> {
    /// Wraps the `LIST` result vector of the running `finalize` callback.
    ///
    /// # Safety
    ///
    /// `raw` must be a valid `LIST` result vector with room for
    /// `offset + count` rows and child element type matching `K`, and this
    /// `ListOutput` must not outlive the callback.
    pub unsafe fn from_raw(raw: duckdb_vector, count: idx_t, offset: idx_t) -> Self {
        let count = to_usize(count);
        let offset = to_usize(offset);
        assert!(!raw.is_null(), "DuckDB passed a null list result vector");
        // SAFETY: `raw` is a live `LIST` result vector (this function's contract).
        let parent_writer = unsafe { VectorWriter::new(raw) };
        // SAFETY: `raw` is a live `LIST` result vector (this function's contract).
        let builder = unsafe { ListBuilder::new(raw) }.with_element_limit(MAX_LIST_CHILD);
        Self {
            raw,
            parent_writer,
            builder,
            offset,
            count,
            _kind: PhantomData,
        }
    }

    /// Number of rows to write.
    pub const fn count(&self) -> usize {
        self.count
    }

    fn idx(&self, i: usize) -> usize {
        assert!(
            i < self.count,
            "result row {i} out of range of {}",
            self.count
        );
        self.offset
            .checked_add(i)
            .expect("list result row index overflow")
    }

    /// Sets result row `i` to `NULL` and clears its `{offset, length}` entry
    /// so stale metadata from reused `DuckDB` output vectors cannot linger.
    pub fn set_null(&mut self, i: usize) {
        let idx = self.idx(i);
        // SAFETY: `raw` is a live `LIST` vector and `idx < offset + count`.
        unsafe { ListVector::set_entry(self.raw, idx, 0, 0) };
        // SAFETY: `idx < offset + count`, which the vector has room for.
        unsafe { self.parent_writer.set_null(idx) };
    }

    /// Commits the child vector size and reports any element-limit overflow as
    /// a SQL error on `info`.
    pub fn finish(self, info: &AggregateFunctionInfo) {
        if self.count == 0 {
            return;
        }
        // SAFETY: every row pushed through `push` wrote all elements it promised.
        if let Err(err) = unsafe { self.builder.try_finish() } {
            info.set_error(err.as_str());
        }
    }
}

impl ListOutput<TimestampListKind> {
    /// Sets result row `i` to the list of `ticks` (microseconds or nanoseconds
    /// since the Unix epoch, matching the overload's list element type); an
    /// empty slice writes an empty list without touching the child writer.
    pub fn push(&mut self, i: usize, ticks: &[i64]) {
        let idx = self.idx(i);
        let write = |child: &mut VectorWriter, base: usize| {
            let _end = base
                .checked_add(ticks.len())
                .expect("list child index overflow");
            // Write element-by-element via raw pointer rather than forming
            // `&mut [i64]` over newly reserved (uninitialized) child slots.
            for (offset, &tick) in ticks.iter().enumerate() {
                // SAFETY: `ListBuilder::push_row` reserved `base + ticks.len()`
                // `i64` elements in the flat child vector.
                unsafe { child.write_i64(base + offset, tick) };
            }
        };
        // SAFETY: `idx` is in bounds of the parent vector, and the child holds
        // `i64` timestamps (`TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, or
        // `TIMESTAMPTZ_NS`).
        unsafe { self.builder.push_row(idx, ticks.len(), write) };
    }
}

impl ListOutput<BoolListKind> {
    /// Sets result row `i` to the list of `values`; an empty slice writes an
    /// empty list without touching the child writer.
    pub fn push(&mut self, i: usize, values: &[bool]) {
        let idx = self.idx(i);
        let write = |child: &mut VectorWriter, base: usize| {
            let _end = base
                .checked_add(values.len())
                .expect("list child index overflow");
            // Write element-by-element via raw pointer rather than forming
            // `&mut [u8]` over newly reserved (uninitialized) child slots.
            for (offset, &v) in values.iter().enumerate() {
                // SAFETY: `ListBuilder::push_row` reserved `base + values.len()`
                // 1-byte `BOOLEAN` elements in the flat child vector.
                unsafe { child.write_bool(base + offset, v) };
            }
        };
        // SAFETY: `idx` is in bounds of the parent vector, and the child holds
        // 1-byte `BOOLEAN` elements.
        unsafe { self.builder.push_row(idx, values.len(), write) };
    }
}

/// Everything a `LIST`-returning aggregate `finalize` callback receives.
pub struct FinalizeList<T: AggregateState, K> {
    /// Reports errors back to `DuckDB`.
    pub info: AggregateFunctionInfo,
    /// The states to read; `states[i]` produces result row `i`.
    pub states: States<T>,
    /// The `LIST` result vector.
    pub out: ListOutput<K>,
}

impl<T: AggregateState, K> FinalizeList<T, K> {
    /// Wraps the arguments of a `LIST`-returning `finalize` callback.
    ///
    /// # Safety
    ///
    /// Same contract as [`Finalize::from_raw`], with `result` a `LIST` vector
    /// whose element type matches `K`.
    pub unsafe fn from_raw(
        info: duckdb_function_info,
        source: *mut duckdb_aggregate_state,
        result: duckdb_vector,
        count: idx_t,
        offset: idx_t,
    ) -> Self {
        // SAFETY: `info` is the running callback's handle (contract).
        let info = unsafe { AggregateFunctionInfo::new(info) };
        // SAFETY: `source` holds `count` initialised pointers (contract).
        let states = unsafe { States::from_raw(source, count) };
        // SAFETY: `result` is a `LIST` vector of element type `K` with room
        // for `offset + count` rows (contract).
        let out = unsafe { ListOutput::from_raw(result, count, offset) };
        Self { info, states, out }
    }
}

// ── Whole-callback bundles ───────────────────────────────────────────────

/// Everything an aggregate `update` callback receives.
pub struct Update<T: AggregateState> {
    /// Reports errors back to `DuckDB`.
    pub info: AggregateFunctionInfo,
    /// The input rows.
    pub chunk: Chunk,
    /// One state pointer per input row.
    pub states: States<T>,
}

impl<T: AggregateState> Update<T> {
    /// Wraps the arguments of the running `update` callback.
    ///
    /// # Safety
    ///
    /// The three handles must be the arguments `DuckDB` passed to the
    /// `update` callback that is running, registered with
    /// `FfiState::<T>` as the aggregate state, and the result must not be
    /// used after the callback returns.
    pub unsafe fn from_raw(
        info: duckdb_function_info,
        input: duckdb_data_chunk,
        states: *mut duckdb_aggregate_state,
    ) -> Self {
        // SAFETY: `info` is the running callback's handle (contract).
        let info = unsafe { AggregateFunctionInfo::new(info) };
        // SAFETY: `input` is the running callback's input chunk (contract).
        let chunk = unsafe { Chunk::from_raw(input) };
        // SAFETY: `states` holds one initialised `FfiState<T>` pointer per
        // input row (contract).
        let states = unsafe { States::from_raw(states, chunk.rows() as idx_t) };
        Self {
            info,
            chunk,
            states,
        }
    }
}

/// Everything an aggregate `combine` callback receives.
pub struct Combine<T: AggregateState> {
    /// Reports errors back to `DuckDB`.
    pub info: AggregateFunctionInfo,
    /// The states to merge from.
    pub source: States<T>,
    /// The states to merge into; `source[i]` is merged into `target[i]`.
    pub target: States<T>,
}

impl<T: AggregateState> Combine<T> {
    /// Wraps the arguments of the running `combine` callback.
    ///
    /// # Safety
    ///
    /// The handles must be the arguments `DuckDB` passed to the `combine`
    /// callback that is running (`source` and `target` each holding `count`
    /// initialised `FfiState::<T>` pointers), and the result must not be
    /// used after the callback returns.
    pub unsafe fn from_raw(
        info: duckdb_function_info,
        source: *mut duckdb_aggregate_state,
        target: *mut duckdb_aggregate_state,
        count: idx_t,
    ) -> Self {
        // SAFETY: `info` is the running callback's handle (contract).
        let info = unsafe { AggregateFunctionInfo::new(info) };
        // SAFETY: `source` holds `count` initialised pointers (contract).
        let source = unsafe { States::from_raw(source, count) };
        // SAFETY: `target` holds `count` initialised pointers (contract).
        let target = unsafe { States::from_raw(target, count) };
        Self {
            info,
            source,
            target,
        }
    }
}

/// Everything an aggregate `finalize` callback receives.
pub struct Finalize<T: AggregateState, K> {
    /// Reports errors back to `DuckDB`.
    pub info: AggregateFunctionInfo,
    /// The states to read; `states[i]` produces result row `i`.
    pub states: States<T>,
    /// The result vector.
    pub out: Output<K>,
}

impl<T: AggregateState, K> Finalize<T, K> {
    /// Wraps the arguments of the running `finalize` callback.
    ///
    /// # Safety
    ///
    /// The handles must be the arguments `DuckDB` passed to the `finalize`
    /// callback that is running: `source` holds `count` initialised
    /// `FfiState::<T>` pointers, and `result` is a vector of the type `K`
    /// names with room for `offset + count` rows. The result must not be used
    /// after the callback returns.
    pub unsafe fn from_raw(
        info: duckdb_function_info,
        source: *mut duckdb_aggregate_state,
        result: duckdb_vector,
        count: idx_t,
        offset: idx_t,
    ) -> Self {
        // SAFETY: `info` is the running callback's handle (contract).
        let info = unsafe { AggregateFunctionInfo::new(info) };
        // SAFETY: `source` holds `count` initialised pointers (contract).
        let states = unsafe { States::from_raw(source, count) };
        // SAFETY: `result` is a vector of type `K` with room for
        // `offset + count` rows (contract).
        let out = unsafe { Output::from_raw(result, count, offset) };
        Self { info, states, out }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::MaybeUninit;

    /// Verifies `read_string_slot` never reads uninitialized trailing bytes on
    /// short inline strings (`len < 12`) — Miri immediately catches any uninit
    /// read here.
    #[test]
    fn read_string_slot_inline_leaves_uninit_tail_untouched() {
        let mut raw = MaybeUninit::<[u8; 16]>::uninit();
        let ptr = raw.as_mut_ptr().cast::<u8>();
        let len: u32 = 3;
        // SAFETY: `raw` is a valid 16-byte stack allocation; initialize bytes 0..4 (`len`).
        unsafe {
            core::ptr::copy_nonoverlapping(len.to_ne_bytes().as_ptr(), ptr, 4);
        }
        // SAFETY: bytes 4..7 lie inside the same 16-byte stack allocation.
        let inline_ptr = unsafe { ptr.add(4) };
        // SAFETY: `inline_ptr` points to 3 writable bytes in `raw`.
        unsafe {
            core::ptr::copy_nonoverlapping(b"abc".as_ptr(), inline_ptr, 3);
        }
        // SAFETY: bytes 0..7 are initialized matching an inline len=3 slot.
        let slot = unsafe { read_string_slot(ptr.cast_const()) };
        assert_eq!(&slot[..4], &len.to_ne_bytes());
        assert_eq!(&slot[4..7], b"abc");
        assert_eq!(&slot[7..], &[0u8; 9]);
    }

    /// Verifies `read_string_slot` reads only `8 + size_of::<*const u8>()`
    /// bytes for pointer-format strings (`len > 12`), leaving any 32-bit
    /// trailing padding (bytes 12..16) uninitialized and unread.
    #[test]
    fn read_string_slot_pointer_leaves_padding_untouched() {
        let mut raw = MaybeUninit::<[u8; 16]>::uninit();
        let ptr = raw.as_mut_ptr().cast::<u8>();
        let len: u32 = 20;
        let payload = b"01234567890123456789";
        let payload_ptr = payload.as_ptr();
        // SAFETY: `raw` is a valid 16-byte stack allocation; initialize bytes 0..4 (`len`).
        unsafe {
            core::ptr::copy_nonoverlapping(len.to_ne_bytes().as_ptr(), ptr, 4);
        }
        // SAFETY: bytes 4..8 lie inside the same 16-byte stack allocation.
        let prefix_ptr = unsafe { ptr.add(4) };
        // SAFETY: `prefix_ptr` points to 4 writable bytes in `raw`.
        unsafe {
            core::ptr::copy_nonoverlapping(b"0123".as_ptr(), prefix_ptr, 4);
        }
        // SAFETY: bytes 8..8+ptr_size lie inside the same 16-byte stack allocation.
        let data_ptr = unsafe { ptr.add(8) };
        // SAFETY: `data_ptr` points to `size_of::<*const u8>()` writable bytes in `raw`.
        unsafe {
            core::ptr::write_unaligned(data_ptr.cast::<*const u8>(), payload_ptr);
        }
        // SAFETY: bytes 0..8+size_of::<*const u8>() are initialized matching a
        // pointer-format slot (`len = 20 > 12`).
        let slot = unsafe { read_string_slot(ptr.cast_const()) };
        assert_eq!(&slot[..4], &len.to_ne_bytes());
        assert_eq!(&slot[4..8], b"0123");
        let ptr_end = 8 + core::mem::size_of::<*const u8>();
        // SAFETY: byte offset 8 lies inside the 16-byte `slot`.
        let slot_ptr = unsafe { slot.as_ptr().add(8) };
        // SAFETY: `slot[8..ptr_end]` holds the copied pointer bytes.
        let roundtrip = unsafe { core::ptr::read_unaligned(slot_ptr.cast::<*const u8>()) };
        assert_eq!(roundtrip, payload_ptr);
        assert!(slot[ptr_end..].iter().all(|&b| b == 0));
    }

    /// Verifies `read_string_slot` handles an empty (`len == 0`) inline string
    /// with bytes 4..16 completely uninitialized.
    #[test]
    fn read_string_slot_empty_inline() {
        let mut raw = MaybeUninit::<[u8; 16]>::uninit();
        let ptr = raw.as_mut_ptr().cast::<u8>();
        // SAFETY: `raw` is a valid 16-byte stack allocation; initialize only len=0.
        unsafe {
            core::ptr::copy_nonoverlapping(0u32.to_ne_bytes().as_ptr(), ptr, 4);
        }
        // SAFETY: bytes 0..4 are initialized with len = 0.
        let slot = unsafe { read_string_slot(ptr.cast_const()) };
        assert_eq!(slot, [0u8; 16]);
    }

    /// Verifies `slot_matches_prefix` never reads uninitialized trailing bytes
    /// on inline strings (`len < 12`) or mismatches of different lengths.
    #[test]
    fn slot_matches_prefix_leaves_uninit_tail_untouched() {
        let make_inline = |bytes: &[u8]| {
            let mut raw = MaybeUninit::<[u8; 16]>::uninit();
            let ptr = raw.as_mut_ptr().cast::<u8>();
            let len = u32::try_from(bytes.len()).unwrap();
            // SAFETY: `raw` is a 16-byte stack slot; write `len` into bytes 0..4.
            unsafe {
                core::ptr::copy_nonoverlapping(len.to_ne_bytes().as_ptr(), ptr, 4);
            }
            // SAFETY: bytes `4..4 + len` lie within `raw`.
            let inline_ptr = unsafe { ptr.add(4) };
            // SAFETY: `inline_ptr` points to `bytes.len()` writable bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), inline_ptr, bytes.len());
            }
            raw
        };
        let a = make_inline(b"fwd");
        let b = make_inline(b"fwd");
        let c = make_inline(b"bwd");
        let d = make_inline(b"forward");
        // SAFETY: `a` has bytes 0..7 initialized (`len = 3`).
        let first = unsafe { read_string_slot(a.as_ptr().cast::<u8>()) };
        let first_prefix = &first[..string_slot_init_len(3)];
        // SAFETY: `b` has bytes 0..7 initialized (`len = 3`).
        assert!(unsafe { slot_matches_prefix(b.as_ptr().cast::<u8>(), 3, first_prefix) });
        // SAFETY: `c` has bytes 0..7 initialized (`len = 3`).
        assert!(!unsafe { slot_matches_prefix(c.as_ptr().cast::<u8>(), 3, first_prefix) });
        // SAFETY: `d` has bytes 0..11 initialized (`len = 7`).
        assert!(!unsafe { slot_matches_prefix(d.as_ptr().cast::<u8>(), 3, first_prefix) });

        // Pointer-format slots (`len > 12`) must also compare only the
        // initialized `8 + size_of::<*const u8>()` bytes (leaving any 32-bit
        // trailing padding unread).
        let make_ptr = |payload: &[u8]| {
            let mut raw = MaybeUninit::<[u8; 16]>::uninit();
            let ptr = raw.as_mut_ptr().cast::<u8>();
            let len = u32::try_from(payload.len()).unwrap();
            // SAFETY: `raw` is a 16-byte stack slot; write `len` into bytes 0..4.
            unsafe {
                core::ptr::copy_nonoverlapping(len.to_ne_bytes().as_ptr(), ptr, 4);
            }
            // SAFETY: bytes 4..8 lie within `raw`.
            let prefix_ptr = unsafe { ptr.add(4) };
            // SAFETY: `prefix_ptr` points to 4 writable bytes in `raw`.
            unsafe {
                core::ptr::copy_nonoverlapping(payload.as_ptr(), prefix_ptr, 4);
            }
            // SAFETY: bytes `8..8 + size_of::<*const u8>()` lie within `raw`.
            let data_ptr = unsafe { ptr.add(8) };
            // SAFETY: `data_ptr` points to `size_of::<*const u8>()` writable bytes.
            unsafe {
                core::ptr::write_unaligned(data_ptr.cast::<*const u8>(), payload.as_ptr());
            }
            raw
        };
        let payload_a = b"strict_order, strict_once";
        let payload_b = b"strict_order, allow_entry";
        let pa = make_ptr(payload_a);
        let pa_same = make_ptr(payload_a);
        let pb = make_ptr(payload_b);
        let ptr_len = u32::try_from(payload_a.len()).unwrap();
        // SAFETY: `pa` has bytes `0..8 + size_of::<*const u8>()` initialized.
        let first_ptr = unsafe { read_string_slot(pa.as_ptr().cast::<u8>()) };
        let first_ptr_prefix = &first_ptr[..string_slot_init_len(ptr_len)];
        // SAFETY: `pa_same` has identical length, prefix, and pointer bytes initialized.
        assert!(unsafe {
            slot_matches_prefix(pa_same.as_ptr().cast::<u8>(), ptr_len, first_ptr_prefix)
        });
        // SAFETY: `pb` has a distinct pointer (same length and 4-byte prefix).
        assert!(!unsafe {
            slot_matches_prefix(pb.as_ptr().cast::<u8>(), ptr_len, first_ptr_prefix)
        });
    }

    #[test]
    fn all_bits_valid_handles_word_and_tail_boundaries() {
        // Empty chunk is vacuously valid.
        assert!(all_bits_valid(&[], 0));
        // 1 row: only bit 0 matters (ignored tail bits may be 0).
        assert!(all_bits_valid(&[1], 1));
        assert!(!all_bits_valid(&[0], 1));
        assert!(!all_bits_valid(&[u64::MAX ^ 1], 1));
        // 63 rows: bits 0..63 must be set, bit 63 ignored.
        assert!(all_bits_valid(&[u64::MAX >> 1], 63));
        assert!(!all_bits_valid(&[(u64::MAX >> 1) ^ (1 << 62)], 63));
        // 64 rows: entire word 0 must be u64::MAX.
        assert!(all_bits_valid(&[u64::MAX], 64));
        assert!(!all_bits_valid(&[u64::MAX ^ (1 << 63)], 64));
        // 65 rows: word 0 == u64::MAX and bit 0 of word 1 == 1.
        assert!(all_bits_valid(&[u64::MAX, 1], 65));
        assert!(!all_bits_valid(&[u64::MAX, 0], 65));
        assert!(!all_bits_valid(&[u64::MAX ^ 1, 1], 65));
        // 130 rows: 2 full words + 2 tail bits.
        assert!(all_bits_valid(&[u64::MAX, u64::MAX, 0b11], 130));
        assert!(!all_bits_valid(&[u64::MAX, u64::MAX, 0b01], 130));
    }

    #[test]
    fn word_range_mask_matches_bit_by_bit_oracle() {
        for (start, end) in [
            (0usize, 1usize),
            (0, 63),
            (0, 64),
            (0, 65),
            (1, 64),
            (63, 64),
            (63, 65),
            (64, 65),
            (64, 128),
            (10, 20),
            (50, 140),
            (127, 130),
        ] {
            let first = start / 64;
            let last = (end - 1) / 64;
            for word_idx in first..=last {
                let got = word_range_mask(word_idx, start, end);
                let mut expected = 0u64;
                for bit in 0..64 {
                    let row = word_idx * 64 + bit;
                    if row >= start && row < end {
                        expected |= 1u64 << bit;
                    }
                }
                assert_eq!(got, expected, "range {start}..{end}, word {word_idx}");
            }
        }
    }
}
