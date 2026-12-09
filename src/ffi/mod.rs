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
//!   init/destroy lifecycle and null-checked `with_state_mut()` accessors.
//! - `quack_rs::aggregate_update_callback!`, `aggregate_combine_callback!`, and
//!   `aggregate_finalize_callback!` — generate every aggregate's update,
//!   combine, and finalize callbacks with a panic guard that reports a panic as
//!   a SQL error instead of unwinding into `DuckDB` (the release profile uses
//!   `panic = "unwind"` so the guard is effective).
//! - [`quack_rs::vector::VectorReader`] — safe vector reading (`read_bool()`,
//!   `read_str()`, `read_i64()`, `read_interval()`).
//! - [`quack_rs::vector::VectorWriter`] — safe vector writing (`write_i32()`,
//!   `write_bool()`, `write_varchar()`, `set_null()` with automatic validity
//!   bitmap setup).
//! - [`quack_rs::vector::complex::ListVector`] — safe LIST vector output
//!   (`reserve()`, `set_size()`, `set_entry()`, `child_writer()`).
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
//! slots, registering 794 overloads on `DuckDB` 1.x and 1,048 overloads on
//! `DuckDB` 2.0+.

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
pub const BASE_TIMESTAMP_TYPES: [TypeId; 3] =
    [TypeId::Timestamp, TypeId::TimestampTz, TypeId::TimestampNs];

/// All timestamp types supported on `DuckDB` `v2.0.0+`, adding `TIMESTAMPTZ_NS`
/// (`i64` nanoseconds since the Unix epoch in UTC).
pub const ALL_TIMESTAMP_TYPES: [TypeId; 4] = [
    TypeId::Timestamp,
    TypeId::TimestampTz,
    TypeId::TimestampNs,
    TypeId::TimestampTzNs,
];

/// Returns the [`TimestampUnit`] for a registered timestamp [`TypeId`].
#[must_use]
pub const fn timestamp_unit_for(ts: TypeId) -> TimestampUnit {
    match ts {
        TypeId::TimestampNs | TypeId::TimestampTzNs => TimestampUnit::Nanos,
        _ => TimestampUnit::Micros,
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
    fn timestamp_unit_for_maps_all_four_types() {
        assert_eq!(timestamp_unit_for(TypeId::Timestamp), TimestampUnit::Micros);
        assert_eq!(
            timestamp_unit_for(TypeId::TimestampTz),
            TimestampUnit::Micros
        );
        assert_eq!(
            timestamp_unit_for(TypeId::TimestampNs),
            TimestampUnit::Nanos
        );
        assert_eq!(
            timestamp_unit_for(TypeId::TimestampTzNs),
            TimestampUnit::Nanos
        );
    }

    #[test]
    fn mock_registrar_verifies_base_three_timestamp_type_registration() {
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
        assert_eq!(count_for("sessionize"), 3);
        assert_eq!(count_for("window_funnel"), 192);
        assert_eq!(count_for("sequence_match"), 93);
        assert_eq!(count_for("sequence_count"), 93);
        assert_eq!(count_for("sequence_next_node"), 96);

        let sessionize_sig = agg_sigs.iter().find(|s| s.name == "sessionize").unwrap();
        assert_eq!(
            sessionize_sig.overloads,
            vec![
                vec![TypeId::Timestamp, TypeId::Interval],
                vec![TypeId::TimestampTz, TypeId::Interval],
                vec![TypeId::TimestampNs, TypeId::Interval],
            ]
        );

        let version_sigs = mock.scalar_signatures();
        assert_eq!(version_sigs.len(), 1);
        assert_eq!(version_sigs[0].name, "behavioral_version");
        assert_eq!(version_sigs[0].return_type, Some(TypeId::Varchar));
        assert_eq!(version_sigs[0].overloads, vec![(vec![], false)]);
    }

    #[test]
    fn mock_registrar_verifies_all_four_timestamp_type_registration() {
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
        assert_eq!(count_for("sessionize"), 4);
        assert_eq!(count_for("window_funnel"), 256);
        assert_eq!(count_for("sequence_match"), 124);
        assert_eq!(count_for("sequence_count"), 124);
        assert_eq!(count_for("sequence_next_node"), 128);

        // Verify TIMESTAMPTZ_NS overload is present in every timestamp-taking set.
        for name in [
            "sessionize",
            "window_funnel",
            "sequence_match",
            "sequence_count",
            "sequence_next_node",
        ] {
            let sig = agg_sigs.iter().find(|s| s.name == name).unwrap();
            assert!(
                sig.overloads
                    .iter()
                    .any(|params| params.contains(&TypeId::TimestampTzNs)),
                "{name} missing TIMESTAMPTZ_NS overload"
            );
            assert!(
                sig.overloads
                    .iter()
                    .any(|params| params.contains(&TypeId::TimestampNs)),
                "{name} missing TIMESTAMP_NS overload"
            );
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
