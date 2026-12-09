// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! FFI bindings for registering behavioral analytics functions with `DuckDB`.
//!
//! # Architecture
//!
//! Every module uses the `quack-rs` v0.21.0 SDK for registration, state
//! management, and vector I/O:
//!
//! - [`quack_rs::aggregate::AggregateFunctionSetBuilder`] — registers function
//!   sets with N overloads. Supports both simple returns (`.returns(TypeId)`) and
//!   parameterized returns (`.returns_logical(LogicalType)`) for `LIST(T)` types.
//! - [`quack_rs::aggregate::FfiState<T>`] — `#[repr(C)]` wrapper providing safe
//!   init/destroy lifecycle and null-checked `with_state_mut()` accessors. All
//!   five states (24–104 B on 64-bit) fit inside `quack-rs`'s 256-byte inline
//!   arena limit, avoiding per-group `Box` allocations.
//! - `quack_rs::aggregate_update_callback!`, `aggregate_combine_callback!`, and
//!   `aggregate_finalize_callback!` — generate every aggregate's update,
//!   combine, and finalize callbacks with a panic guard that reports a panic as
//!   a SQL error instead of unwinding into `DuckDB` (the release profile uses
//!   `panic = "unwind"` so the guard is effective).
//! - [`quack_rs::vector::VectorReader`] — safe vector reading (`read_bool()`,
//!   `try_read_str()`, `read_i64()`, `read_interval()`, `validity_words()`).
//! - [`quack_rs::vector::VectorWriter`] — safe vector writing (`write_i32()`,
//!   `write_bool()`, `write_varchar()`, `set_null()` with automatic validity
//!   bitmap setup).
//! - [`quack_rs::vector::complex::ListVector`] / `ListBuilder` — safe bounded
//!   LIST vector output.
//! - [`quack_rs::types::LogicalType::list()`] — RAII construction of `LIST(T)`
//!   types for `returns_logical()` and function registration.
//!
//! All 8 aggregate functions use quack-rs builders for registration, as
//! function sets (`AggregateFunctionSetBuilder`): the seven variadic functions
//! have one overload per condition count (and per timestamp type), including
//! `retention`, `window_funnel_events`, and `sequence_match_events`, which use
//! `.returns_logical(LogicalType::list(...))` for their `LIST(T)` return
//! types; [`sessionize`] has a fixed argument list with one overload per
//! timestamp type. [`version`] registers the `behavioral_version()` scalar
//! through quack-rs's scalar builder. No module in this crate registers through
//! raw `libduckdb-sys` calls.
//!
//! # Entry Point
//!
//! Registration uses the [`quack_rs::entry_point_v2!`] macro, which provides a
//! [`Connection`](quack_rs::connection::Connection) implementing the
//! [`Registrar`] trait — a version-agnostic API for registering extension
//! components. The extension uses only the stable `DuckDB` C API (stamped C API
//! version v1.2.0, ABI type `C_STRUCT`), so one binary loads into `DuckDB`
//! 1.3.2 and later releases. `TIMESTAMPTZ_NS` (added in `DuckDB` 2.0.0) is
//! probed dynamically via [`LogicalType::try_new`] using only stable C API
//! slots, registering 1,556 overloads on `DuckDB` 1.x (`DATE`, `TIMESTAMP_S`,
//! `TIMESTAMP_MS`, `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`) and 1,810
//! overloads on `DuckDB` 2.0+ (`+ TIMESTAMPTZ_NS`).

pub mod retention;
pub mod sequence;
pub mod sequence_match_events;
pub mod sequence_next_node;
pub mod sessionize;
pub mod version;
pub mod view;
pub mod window_funnel;
pub mod window_funnel_events;

use crate::common::timestamp::TimestampUnit;
use quack_rs::connection::Registrar;
use quack_rs::error::ExtensionError;
use quack_rs::types::{LogicalType, TypeId};

/// Timestamp types supported on every `DuckDB` release (`v1.3.2+`):
///
/// - `TIMESTAMP` and `TIMESTAMPTZ`: `i64` microseconds since the Unix epoch.
/// - `TIMESTAMP_NS`: `i64` nanoseconds since the Unix epoch.
/// - `DATE`: `i32` days since 1970-01-01 (converted to `i64` microseconds).
/// - `TIMESTAMP_S`: `i64` seconds since epoch (converted to `i64` microseconds).
/// - `TIMESTAMP_MS`: `i64` milliseconds since epoch (converted to `i64` microseconds).
///
/// Registering `DATE`, `TIMESTAMP_S`, and `TIMESTAMP_MS` natively avoids
/// `DuckDB`'s implicit cast preference for `TIMESTAMP_NS` (`TargetTypeCost`
/// 119 < 120), preserving full `±290,000`-year range and `TIMESTAMP[]` return
/// types on `*_events` functions.
pub const BASE_TIMESTAMP_TYPES: [TypeId; 6] = [
    TypeId::Timestamp,
    TypeId::TimestampTz,
    TypeId::TimestampNs,
    TypeId::Date,
    TypeId::TimestampS,
    TypeId::TimestampMs,
];

/// All timestamp types supported on `DuckDB` `v2.0.0+`, adding `TIMESTAMPTZ_NS`
/// (`i64` nanoseconds since the Unix epoch in UTC).
pub const ALL_TIMESTAMP_TYPES: [TypeId; 7] = [
    TypeId::Timestamp,
    TypeId::TimestampTz,
    TypeId::TimestampNs,
    TypeId::TimestampTzNs,
    TypeId::Date,
    TypeId::TimestampS,
    TypeId::TimestampMs,
];

/// Physical storage and unit representation of a registered timestamp input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampInputKind {
    /// `TIMESTAMP` or `TIMESTAMPTZ`: flat `i64` microseconds since epoch.
    Micros,
    /// `TIMESTAMP_NS` or `TIMESTAMPTZ_NS`: flat `i64` nanoseconds since epoch.
    Nanos,
    /// `DATE`: flat `i32` days since 1970-01-01, converted to `i64` micros.
    Date,
    /// `TIMESTAMP_S`: flat `i64` seconds since epoch, converted to `i64` micros.
    Seconds,
    /// `TIMESTAMP_MS`: flat `i64` millis since epoch, converted to `i64` micros.
    Millis,
}

impl TimestampInputKind {
    /// Returns the internal aggregate state [`TimestampUnit`] for this input.
    #[must_use]
    #[inline]
    pub const fn unit(self) -> TimestampUnit {
        match self {
            Self::Nanos => TimestampUnit::Nanos,
            Self::Micros | Self::Date | Self::Seconds | Self::Millis => TimestampUnit::Micros,
        }
    }
}

/// Returns the [`TimestampInputKind`] for a registered timestamp [`TypeId`].
#[must_use]
pub const fn timestamp_input_kind_for(ts: TypeId) -> TimestampInputKind {
    match ts {
        TypeId::TimestampNs | TypeId::TimestampTzNs => TimestampInputKind::Nanos,
        TypeId::Date => TimestampInputKind::Date,
        TypeId::TimestampS => TimestampInputKind::Seconds,
        TypeId::TimestampMs => TimestampInputKind::Millis,
        _ => TimestampInputKind::Micros,
    }
}

/// Returns the element [`TypeId`] of the `LIST` returned by
/// `window_funnel_events` and `sequence_match_events` for an overload whose
/// input timestamp column has type `ts`.
///
/// `DATE`, `TIMESTAMP_S`, and `TIMESTAMP_MS` convert to microsecond
/// `TIMESTAMP` values internally and return `TIMESTAMP[]` (preserving
/// `v0.11.0` compatibility); `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, and
/// `TIMESTAMPTZ_NS` preserve their exact input type.
#[must_use]
pub const fn output_ts_type(ts: TypeId) -> TypeId {
    match ts {
        TypeId::Date | TypeId::TimestampS | TypeId::TimestampMs => TypeId::Timestamp,
        _ => ts,
    }
}

/// Probes the running `DuckDB` engine for `TIMESTAMPTZ_NS` support using only
/// stable C API slots (`LogicalType::try_new(TypeId::TimestampTzNs)` checks
/// `duckdb_library_version` before creating the type, so `DuckDB` 1.x returns
/// `Err` safely without ever sending type id 42).
#[must_use]
pub fn supported_timestamp_types() -> &'static [TypeId] {
    if LogicalType::try_new(TypeId::TimestampTzNs).is_ok() {
        &ALL_TIMESTAMP_TYPES
    } else {
        &BASE_TIMESTAMP_TYPES
    }
}

/// Registers all behavioral analytics functions on any [`Registrar`] handle,
/// dynamically enabling `TIMESTAMPTZ_NS` overloads on `DuckDB` `2.0.0+`.
///
/// Called from the `quack_rs::entry_point_v2!` macro closure in `lib.rs`.
///
/// # Errors
///
/// Returns an error if any function registration fails.
pub fn register_all<R: Registrar>(con: &R) -> Result<(), ExtensionError> {
    register_all_with_timestamp_types(con, supported_timestamp_types())
}

/// Registers all behavioral analytics functions on `con` for an explicit list
/// of timestamp [`TypeId`]s.
///
/// # Errors
///
/// Returns an error if any function registration fails.
pub fn register_all_with_timestamp_types<R: Registrar>(
    con: &R,
    ts_types: &[TypeId],
) -> Result<(), ExtensionError> {
    sessionize::register_sessionize(con, ts_types)?;
    retention::register_retention(con)?;
    window_funnel::register_window_funnel(con, ts_types)?;
    window_funnel_events::register_window_funnel_events(con, ts_types)?;
    sequence::register_sequence_match(con, ts_types)?;
    sequence::register_sequence_count(con, ts_types)?;
    sequence_match_events::register_sequence_match_events(con, ts_types)?;
    sequence_next_node::register_sequence_next_node(con, ts_types)?;
    version::register_behavioral_version(con)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quack_rs_tools::testing::MockRegistrar;

    /// Registers the six functions whose builders use only [`TypeId`]s (no
    /// `LogicalType::list`, which needs a live `DuckDB` dispatch table to
    /// create and drop; those three `LIST`-returning functions are verified
    /// against live `DuckDB` in `tests/extension_load.rs`).
    fn register_type_id_only<R: Registrar>(
        con: &R,
        ts_types: &[TypeId],
    ) -> Result<(), ExtensionError> {
        sessionize::register_sessionize(con, ts_types)?;
        window_funnel::register_window_funnel(con, ts_types)?;
        sequence::register_sequence_match(con, ts_types)?;
        sequence::register_sequence_count(con, ts_types)?;
        sequence_next_node::register_sequence_next_node(con, ts_types)?;
        version::register_behavioral_version(con)?;
        Ok(())
    }

    #[test]
    fn timestamp_unit_kind_and_output_type_map_all_seven_types() {
        assert_eq!(
            timestamp_input_kind_for(TypeId::Timestamp).unit(),
            TimestampUnit::Micros
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::TimestampTz).unit(),
            TimestampUnit::Micros
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::TimestampNs).unit(),
            TimestampUnit::Nanos
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::TimestampTzNs).unit(),
            TimestampUnit::Nanos
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::Date).unit(),
            TimestampUnit::Micros
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::TimestampS).unit(),
            TimestampUnit::Micros
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::TimestampMs).unit(),
            TimestampUnit::Micros
        );

        assert_eq!(
            timestamp_input_kind_for(TypeId::Timestamp),
            TimestampInputKind::Micros
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::TimestampTz),
            TimestampInputKind::Micros
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::TimestampNs),
            TimestampInputKind::Nanos
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::TimestampTzNs),
            TimestampInputKind::Nanos
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::Date),
            TimestampInputKind::Date
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::TimestampS),
            TimestampInputKind::Seconds
        );
        assert_eq!(
            timestamp_input_kind_for(TypeId::TimestampMs),
            TimestampInputKind::Millis
        );

        assert_eq!(output_ts_type(TypeId::Timestamp), TypeId::Timestamp);
        assert_eq!(output_ts_type(TypeId::TimestampTz), TypeId::TimestampTz);
        assert_eq!(output_ts_type(TypeId::TimestampNs), TypeId::TimestampNs);
        assert_eq!(output_ts_type(TypeId::TimestampTzNs), TypeId::TimestampTzNs);
        assert_eq!(output_ts_type(TypeId::Date), TypeId::Timestamp);
        assert_eq!(output_ts_type(TypeId::TimestampS), TypeId::Timestamp);
        assert_eq!(output_ts_type(TypeId::TimestampMs), TypeId::Timestamp);
    }

    #[test]
    fn mock_registrar_verifies_base_six_timestamp_type_registration() {
        let mock = MockRegistrar::new();
        register_type_id_only(&mock, &BASE_TIMESTAMP_TYPES).unwrap();

        assert_eq!(mock.total_registrations(), 6);
        assert!(mock.has_scalar("behavioral_version"));
        for name in [
            "sessionize",
            "window_funnel",
            "sequence_match",
            "sequence_count",
            "sequence_next_node",
        ] {
            assert!(mock.has_aggregate_set(name), "missing aggregate set {name}");
        }

        let agg_sigs = mock.aggregate_signatures();
        let count_for = |name: &str| {
            agg_sigs
                .iter()
                .find(|s| s.name == name)
                .map_or(0, |s| s.overloads.len())
        };
        assert_eq!(count_for("sessionize"), 6);
        assert_eq!(count_for("window_funnel"), 384);
        assert_eq!(count_for("sequence_match"), 186);
        assert_eq!(count_for("sequence_count"), 186);
        assert_eq!(count_for("sequence_next_node"), 192);

        let sessionize_sig = agg_sigs.iter().find(|s| s.name == "sessionize").unwrap();
        assert_eq!(
            sessionize_sig.overloads,
            vec![
                vec![TypeId::Timestamp, TypeId::Interval],
                vec![TypeId::TimestampTz, TypeId::Interval],
                vec![TypeId::TimestampNs, TypeId::Interval],
                vec![TypeId::Date, TypeId::Interval],
                vec![TypeId::TimestampS, TypeId::Interval],
                vec![TypeId::TimestampMs, TypeId::Interval],
            ]
        );

        let version_sigs = mock.scalar_signatures();
        assert_eq!(version_sigs.len(), 1);
        assert_eq!(version_sigs[0].name, "behavioral_version");
        assert_eq!(version_sigs[0].return_type, Some(TypeId::Varchar));
        assert_eq!(version_sigs[0].overloads, vec![(vec![], false)]);
    }

    #[test]
    fn mock_registrar_verifies_all_seven_timestamp_type_registration() {
        let mock = MockRegistrar::new();
        register_type_id_only(&mock, &ALL_TIMESTAMP_TYPES).unwrap();

        assert_eq!(mock.total_registrations(), 6);
        let agg_sigs = mock.aggregate_signatures();
        let count_for = |name: &str| {
            agg_sigs
                .iter()
                .find(|s| s.name == name)
                .map_or(0, |s| s.overloads.len())
        };
        assert_eq!(count_for("sessionize"), 7);
        assert_eq!(count_for("window_funnel"), 448);
        assert_eq!(count_for("sequence_match"), 217);
        assert_eq!(count_for("sequence_count"), 217);
        assert_eq!(count_for("sequence_next_node"), 224);

        // Verify all 7 timestamp types are registered in every timestamp-taking set.
        for name in [
            "sessionize",
            "window_funnel",
            "sequence_match",
            "sequence_count",
            "sequence_next_node",
        ] {
            let sig = agg_sigs.iter().find(|s| s.name == name).unwrap();
            for ts in ALL_TIMESTAMP_TYPES {
                assert!(
                    sig.overloads.iter().any(|params| params.contains(&ts)),
                    "{name} missing {ts:?} overload"
                );
            }
        }
    }

    #[test]
    fn ffi_state_sizes_match_expected_inline_budgets() {
        use crate::retention::RetentionState;
        use crate::sequence::SequenceState;
        use crate::sequence_next_node::SequenceNextNodeState;
        use crate::sessionize::SessionizeBoundaryState;
        use crate::window_funnel::WindowFunnelState;
        use quack_rs::aggregate::FfiState;

        // Every state fits well inside quack-rs's 256-byte inline arena limit.
        assert!(FfiState::<SessionizeBoundaryState>::size() <= 64);
        assert!(FfiState::<RetentionState>::size() <= 64);
        assert!(FfiState::<WindowFunnelState>::size() <= 256);
        assert!(FfiState::<SequenceState>::size() <= 256);
        assert!(FfiState::<SequenceNextNodeState>::size() <= 256);

        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(FfiState::<SessionizeBoundaryState>::size(), 56);
            assert_eq!(FfiState::<RetentionState>::size(), 24);
            assert_eq!(FfiState::<WindowFunnelState>::size(), 72);
            assert_eq!(FfiState::<SequenceState>::size(), 80);
            assert_eq!(FfiState::<SequenceNextNodeState>::size(), 104);
        }
    }

    #[test]
    fn mock_registrar_rejects_duplicate_registration_collisions() {
        let mock = MockRegistrar::new();
        sessionize::register_sessionize(&mock, &ALL_TIMESTAMP_TYPES).unwrap();
        let err = sessionize::register_sessionize(&mock, &ALL_TIMESTAMP_TYPES)
            .expect_err("duplicate registration must collide");
        assert!(err.as_str().contains("collides"), "{err}");

        version::register_behavioral_version(&mock).unwrap();
        let err = version::register_behavioral_version(&mock)
            .expect_err("duplicate scalar registration must collide");
        assert!(err.as_str().contains("collides"), "{err}");
    }
}
