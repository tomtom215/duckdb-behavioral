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

use libduckdb_sys::{
    duckdb_aggregate_state, duckdb_data_chunk, duckdb_data_chunk_get_column_count,
    duckdb_data_chunk_get_size, duckdb_data_chunk_get_vector, duckdb_function_info, duckdb_vector,
    duckdb_vector_get_data, idx_t,
};
use quack_rs::aggregate::{AggregateFunctionInfo, AggregateState, FfiState};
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
    raw: duckdb_data_chunk,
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
        let rows = unsafe { duckdb_data_chunk_get_size(raw) };
        // SAFETY: as above.
        let cols = unsafe { duckdb_data_chunk_get_column_count(raw) };
        Self {
            raw,
            rows: to_usize(rows),
            cols: to_usize(cols),
        }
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
        unsafe { duckdb_data_chunk_get_vector(self.raw, col as idx_t) }
    }

    fn reader(&self, col: usize) -> VectorReader {
        self.check_col(col);
        // SAFETY: the chunk is live (`from_raw`'s contract) and `col` is in
        // range (checked above).
        unsafe { VectorReader::new(self.raw, col) }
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

    /// Column `col` as `TIMESTAMP` or `TIMESTAMPTZ` (both int64 microseconds
    /// since the Unix epoch).
    ///
    /// # Safety
    ///
    /// Column `col` of this chunk must be a `TIMESTAMP` or `TIMESTAMP WITH
    /// TIME ZONE` column.
    pub unsafe fn timestamps(&self, col: usize) -> Timestamps {
        Timestamps(self.reader(col))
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

/// A `BOOLEAN` input column.
pub struct Bools(VectorReader);

impl Bools {
    /// Raw byte view (`!= 0` means `true`) when every row is non-`NULL`.
    ///
    /// Reads `u8` (never `bool`) to uphold Pitfall L5 while skipping per-row
    /// bounds and validity checks on the common non-null path.
    #[inline]
    pub fn as_u8_slice_if_all_valid(&self) -> Option<&[u8]> {
        if !self.0.all_valid() {
            return None;
        }
        // SAFETY: the column is registered as `BOOLEAN` (1 byte per row) and
        // `all_valid()` guarantees every row's byte is initialized; reading as
        // `u8` satisfies `VectorReader::as_slice`'s Pitfall L5 requirement.
        Some(unsafe { self.0.as_slice::<u8>() })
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

/// A `TIMESTAMP` or `TIMESTAMPTZ` input column.
pub struct Timestamps(VectorReader);

impl Timestamps {
    /// Bulk slice of microsecond timestamps when every row is non-`NULL`.
    #[inline]
    pub fn as_slice_if_all_valid(&self) -> Option<&[i64]> {
        if !self.0.all_valid() {
            return None;
        }
        // SAFETY: flat `TIMESTAMP`/`TIMESTAMPTZ` vectors store aligned `i64`
        // microsecond values, and `all_valid()` guarantees every slot is
        // initialized.
        Some(unsafe { self.0.as_slice::<i64>() })
    }

    /// Whether row `i` is non-`NULL`.
    #[inline]
    pub fn is_valid(&self, i: usize) -> bool {
        is_valid(&self.0, i)
    }

    /// Microseconds since the Unix epoch at row `i`, or `None` for `NULL`.
    #[inline]
    pub fn get(&self, i: usize) -> Option<i64> {
        if !is_valid(&self.0, i) {
            return None;
        }
        // SAFETY: `i` is in range and row `i` is non-NULL (checked above);
        // the column holds int64 microseconds (constructor contract).
        Some(unsafe { self.0.read_i64(i) })
    }
}

/// An `INTERVAL` input column.
pub struct Intervals(VectorReader);

impl Intervals {
    /// Whether every row in this column is non-`NULL` (no validity bitmap).
    #[inline]
    pub const fn all_valid(&self) -> bool {
        self.0.all_valid()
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
    let init_len = if len <= 12 {
        4 + usize::try_from(len).unwrap_or(0)
    } else {
        8 + core::mem::size_of::<*const u8>()
    };
    let mut out = [0u8; 16];
    // SAFETY: `init_len <= 16` (`4 + 12 == 16`, `8 + 8 == 16` on 64-bit,
    // `8 + 4 == 12` on 32-bit), `base` is readable for `init_len` initialized
    // bytes per caller's contract, and `out` is a distinct stack buffer.
    unsafe { core::ptr::copy_nonoverlapping(base, out.as_mut_ptr(), init_len) };
    out
}

/// A `VARCHAR` input column.
pub struct Varchars {
    reader: VectorReader,
    /// Base pointer to the column's 16-byte `duckdb_string_t` array, for
    /// [`Varchars::slot`].
    slots: *const u8,
}

impl Varchars {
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

/// Packs the conditions that are true at `row` into a bitmask: bit `c` is
/// condition `c`, and `NULL` counts as false.
///
/// The registered overloads pass at most 32 conditions (the width of the
/// mask, `common::event::MAX_EVENT_CONDITIONS`); more would shift past the
/// mask, so tests (debug builds) assert it and the loop caps at 32.
#[inline]
pub fn condition_mask(conditions: &[Bools], row: usize) -> u32 {
    debug_assert!(
        conditions.len() <= u32::BITS as usize,
        "{} conditions do not fit a 32-bit mask",
        conditions.len()
    );
    let mut mask = 0u32;
    for (bit, condition) in conditions.iter().take(u32::BITS as usize).enumerate() {
        mask |= u32::from(condition.is_true(row)) << bit;
    }
    mask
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
/// Marker for a `LIST(TIMESTAMP)` or `LIST(TIMESTAMPTZ)` result vector.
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
    /// Sets result row `i` to the list of `micros` (microseconds since the
    /// Unix epoch); an empty slice writes an empty list without touching the
    /// child writer.
    pub fn push(&mut self, i: usize, micros: &[i64]) {
        let idx = self.idx(i);
        let write = |child: &mut VectorWriter, base: usize| {
            let _end = base
                .checked_add(micros.len())
                .expect("list child index overflow");
            // Write element-by-element via raw pointer rather than forming
            // `&mut [i64]` over newly reserved (uninitialized) child slots.
            for (offset, &us) in micros.iter().enumerate() {
                // SAFETY: `ListBuilder::push_row` reserved `base + micros.len()`
                // `i64` elements in the flat child vector.
                unsafe { child.write_i64(base + offset, us) };
            }
        };
        // SAFETY: `idx` is in bounds of the parent vector, and the child holds
        // `i64` timestamps (`TIMESTAMP` or `TIMESTAMPTZ`).
        unsafe { self.builder.push_row(idx, micros.len(), write) };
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
}
