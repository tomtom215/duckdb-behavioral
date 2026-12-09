// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! Timestamp normalization and interval handling utilities.
//!
//! `DuckDB` stores `TIMESTAMP` / `TIMESTAMPTZ` internally as `i64` microseconds
//! since the Unix epoch, and `TIMESTAMP_NS` / `TIMESTAMPTZ_NS` (`DuckDB` 2.0.0+)
//! as `i64` nanoseconds since the Unix epoch. Intervals are stored as a struct
//! with months, days, and microseconds components.

/// Microseconds per millisecond.
pub const MICROS_PER_MILLI: i64 = 1_000;

/// Microseconds per second.
pub const MICROS_PER_SECOND: i64 = 1_000_000;

/// Microseconds per day (`24 * 60 * 60 * 1_000_000`).
pub const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Nanoseconds per microsecond.
pub const NANOS_PER_MICRO: i64 = 1_000;

/// Nanoseconds per second.
pub const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// `DuckDB` `DATE` sentinel for `+infinity` (`duckdb::date_t::infinity()`).
pub const DATE_INFINITY_DAYS: i32 = i32::MAX;

/// `DuckDB` `DATE` sentinel for `-infinity` (`duckdb::date_t::ninfinity()`).
///
/// Note that this is `-i32::MAX` (`i32::MIN + 1`), not `i32::MIN`: `i32::MIN`
/// is an ordinary finite date outside `TIMESTAMP`'s microsecond range.
pub const DATE_NEGATIVE_INFINITY_DAYS: i32 = -i32::MAX;

/// `DuckDB` `TIMESTAMP` / `TIMESTAMP_S` / `TIMESTAMP_MS` / `TIMESTAMP_NS`
/// sentinel for `+infinity` (`duckdb::timestamp_base_t::infinity()`).
pub const TIMESTAMP_INFINITY: i64 = i64::MAX;

/// `DuckDB` `TIMESTAMP` / `TIMESTAMP_S` / `TIMESTAMP_MS` / `TIMESTAMP_NS`
/// sentinel for `-infinity` (`duckdb::timestamp_base_t::ninfinity()`).
///
/// Note that this is `-i64::MAX` (`i64::MIN + 1`), not `i64::MIN`.
pub const TIMESTAMP_NEGATIVE_INFINITY: i64 = -i64::MAX;

/// Converts a `DuckDB` `DATE` (`i32` days since 1970-01-01) to `i64`
/// microseconds since the Unix epoch, matching `DuckDB`'s `DATE -> TIMESTAMP`
/// cast (`TryCast::Operation<date_t, timestamp_t>`).
///
/// Preserves `DuckDB`'s `±infinity` sentinels (`±i32::MAX -> ±i64::MAX`) and
/// returns `None` if a finite date exceeds `TIMESTAMP`'s `±290,000`-year
/// microsecond range (including `i32::MIN`).
#[must_use]
#[inline]
pub fn date_days_to_micros(days: i32) -> Option<i64> {
    if days == DATE_INFINITY_DAYS {
        Some(TIMESTAMP_INFINITY)
    } else if days == DATE_NEGATIVE_INFINITY_DAYS {
        Some(TIMESTAMP_NEGATIVE_INFINITY)
    } else {
        i64::from(days).checked_mul(MICROS_PER_DAY)
    }
}

/// Converts a `DuckDB` `TIMESTAMP_S` (`i64` seconds since 1970-01-01) to `i64`
/// microseconds since the Unix epoch, preserving `±infinity` (`±i64::MAX`) and
/// returning `None` on finite overflow.
#[must_use]
#[inline]
pub const fn timestamp_s_to_micros(seconds: i64) -> Option<i64> {
    if seconds == TIMESTAMP_INFINITY {
        Some(TIMESTAMP_INFINITY)
    } else if seconds == TIMESTAMP_NEGATIVE_INFINITY {
        Some(TIMESTAMP_NEGATIVE_INFINITY)
    } else {
        seconds.checked_mul(MICROS_PER_SECOND)
    }
}

/// Converts a `DuckDB` `TIMESTAMP_MS` (`i64` milliseconds since 1970-01-01) to
/// `i64` microseconds since the Unix epoch, preserving `±infinity`
/// (`±i64::MAX`) and returning `None` on finite overflow.
#[must_use]
#[inline]
pub const fn timestamp_ms_to_micros(millis: i64) -> Option<i64> {
    if millis == TIMESTAMP_INFINITY {
        Some(TIMESTAMP_INFINITY)
    } else if millis == TIMESTAMP_NEGATIVE_INFINITY {
        Some(TIMESTAMP_NEGATIVE_INFINITY)
    } else {
        millis.checked_mul(MICROS_PER_MILLI)
    }
}

/// Unit of an `i64` timestamp stored in aggregate state.
///
/// `TIMESTAMP` and `TIMESTAMPTZ` columns store microseconds since the Unix
/// epoch ([`Micros`](Self::Micros)); `TIMESTAMP_NS` and `TIMESTAMPTZ_NS`
/// (`DuckDB` 2.0.0+) columns store nanoseconds since the Unix epoch
/// ([`Nanos`](Self::Nanos)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimestampUnit {
    /// Microseconds since Unix epoch (`TIMESTAMP`, `TIMESTAMPTZ`).
    #[default]
    Micros,
    /// Nanoseconds since Unix epoch (`TIMESTAMP_NS`, `TIMESTAMPTZ_NS`).
    Nanos,
}

impl TimestampUnit {
    /// Ticks per second for this unit (`1_000_000` for [`Micros`](Self::Micros),
    /// `1_000_000_000` for [`Nanos`](Self::Nanos)).
    #[must_use]
    #[inline]
    pub const fn ticks_per_second(self) -> u64 {
        match self {
            Self::Micros => MICROS_PER_SECOND.cast_unsigned(),
            Self::Nanos => NANOS_PER_SECOND.cast_unsigned(),
        }
    }

    /// Converts a signed microsecond span (e.g. from [`interval_to_micros`])
    /// into a `u64` span in this unit's ticks.
    ///
    /// Negative spans clamp to `0` (matching direct-caller safety in
    /// `sessionize` and `window_funnel`; SQL callbacks reject negative
    /// intervals up front).
    ///
    /// For [`Nanos`](Self::Nanos), scaling by `1_000` uses saturating `u64`
    /// multiplication (`saturating_mul`, saturating at `u64::MAX`). Because
    /// the maximum gap between any two `i64` nanosecond timestamps is
    /// `i64::MAX - i64::MIN == u64::MAX` (~584.94 years), any interval
    /// strictly larger than `u64::MAX` nanoseconds yields the exact same
    /// result for both `gap <= window` (`true`) and `gap > threshold`
    /// (`false`) as `u64::MAX`, without overflowing even when
    /// `[profile.release] overflow-checks = true`.
    #[must_use]
    #[inline]
    pub const fn micros_to_ticks_u64(self, micros: i64) -> u64 {
        if micros <= 0 {
            return 0;
        }
        let us = micros.cast_unsigned();
        match self {
            Self::Micros => us,
            Self::Nanos => us.saturating_mul(NANOS_PER_MICRO.cast_unsigned()),
        }
    }

    /// Combines two units during aggregate `combine`, treating
    /// [`Micros`](Self::Micros) (the default of a fresh target state) as the
    /// identity element.
    #[must_use]
    #[inline]
    pub const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Nanos, _) | (_, Self::Nanos) => Self::Nanos,
            (Self::Micros, Self::Micros) => Self::Micros,
        }
    }
}

/// Converts a `DuckDB` interval to microseconds.
///
/// `DuckDB` intervals have three components: months, days, microseconds.
/// For behavioral analytics, we only support intervals expressible in exact
/// microseconds (days + micros). Month-based intervals are ambiguous (28-31 days)
/// and will cause this function to return `None`.
///
/// # Layout
///
/// `DuckDB`'s `duckdb_interval` C struct is:
/// ```c
/// typedef struct {
///     int32_t months;
///     int32_t days;
///     int64_t micros;
/// } duckdb_interval;
/// ```
///
/// In memory as bytes (16 bytes total):
/// - bytes 0..4: months (i32)
/// - bytes 4..8: days (i32)
/// - bytes 8..16: micros (i64)
#[must_use]
#[inline]
pub fn interval_to_micros(months: i32, days: i32, micros: i64) -> Option<i64> {
    if months != 0 {
        return None;
    }
    // Exact total in i128 (cannot overflow: |days * MICROS_PER_DAY| < 2^68),
    // then one range check. Checking the day product alone would reject a
    // mixed-sign interval whose total fits in i64.
    let total = i128::from(days) * i128::from(MICROS_PER_DAY) + i128::from(micros);
    i64::try_from(total).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_interval_to_micros_mixed_sign_total_in_range() {
        // The day part alone overflows i64, the total does not.
        let days = i32::try_from(i64::MAX / MICROS_PER_DAY + 1).unwrap();
        let micros = -MICROS_PER_DAY;
        let expected = (i64::MAX / MICROS_PER_DAY) * MICROS_PER_DAY;
        assert_eq!(interval_to_micros(0, days, micros), Some(expected));
        // A total past i64::MAX is still rejected.
        assert_eq!(interval_to_micros(0, i32::MAX, i64::MAX), None);
        assert_eq!(interval_to_micros(0, i32::MIN, i64::MIN), None);
    }

    #[test]
    fn test_interval_to_micros_basic() {
        // 30 minutes = 30 * 60 * 1_000_000 = 1_800_000_000 microseconds
        assert_eq!(interval_to_micros(0, 0, 1_800_000_000), Some(1_800_000_000));
    }

    #[test]
    fn test_interval_to_micros_days() {
        // 1 day = 86_400_000_000 microseconds
        assert_eq!(interval_to_micros(0, 1, 0), Some(MICROS_PER_DAY));
    }

    #[test]
    fn test_interval_to_micros_days_and_micros() {
        // 1 day + 1 hour
        let one_hour = 3_600_000_000_i64;
        assert_eq!(
            interval_to_micros(0, 1, one_hour),
            Some(MICROS_PER_DAY + one_hour)
        );
    }

    #[test]
    fn test_interval_to_micros_rejects_months() {
        assert_eq!(interval_to_micros(1, 0, 0), None);
        assert_eq!(interval_to_micros(-1, 0, 0), None);
        assert_eq!(interval_to_micros(12, 0, 0), None);
    }

    #[test]
    fn test_interval_to_micros_zero() {
        assert_eq!(interval_to_micros(0, 0, 0), Some(0));
    }

    #[test]
    fn test_interval_to_micros_negative() {
        assert_eq!(interval_to_micros(0, 0, -1_000_000), Some(-1_000_000));
    }

    #[test]
    fn test_interval_to_micros_overflow_days_max() {
        // i32::MAX days * MICROS_PER_DAY overflows i64
        assert_eq!(interval_to_micros(0, i32::MAX, 0), None);
    }

    #[test]
    fn test_interval_to_micros_overflow_days_min() {
        // i32::MIN days * MICROS_PER_DAY overflows i64
        assert_eq!(interval_to_micros(0, i32::MIN, 0), None);
    }

    #[test]
    fn test_interval_to_micros_overflow_addition() {
        // Large days + large micros overflows the addition
        let large_days = 100_000; // 100k days fits in checked_mul
        let day_micros = i64::from(large_days) * MICROS_PER_DAY;
        // Adding i64::MAX to day_micros must overflow
        assert_eq!(
            interval_to_micros(0, large_days, i64::MAX - day_micros + 1),
            None
        );
    }

    #[test]
    fn test_interval_to_micros_negative_days() {
        assert_eq!(interval_to_micros(0, -1, 0), Some(-MICROS_PER_DAY));
    }

    #[test]
    fn test_interval_to_micros_large_valid() {
        // 365 days should be fine
        let expected = 365 * MICROS_PER_DAY;
        assert_eq!(interval_to_micros(0, 365, 0), Some(expected));
    }

    #[test]
    fn test_timestamp_unit_ticks_per_second() {
        assert_eq!(TimestampUnit::Micros.ticks_per_second(), 1_000_000);
        assert_eq!(TimestampUnit::Nanos.ticks_per_second(), 1_000_000_000);
        assert_eq!(TimestampUnit::default(), TimestampUnit::Micros);
    }

    #[test]
    fn test_micros_to_ticks_u64_exact_and_saturating() {
        // Non-positive values clamp to 0 for both units.
        for v in [i64::MIN, -1_000_000, -1, 0] {
            assert_eq!(TimestampUnit::Micros.micros_to_ticks_u64(v), 0);
            assert_eq!(TimestampUnit::Nanos.micros_to_ticks_u64(v), 0);
        }
        // Micros passes positive values through unchanged.
        assert_eq!(TimestampUnit::Micros.micros_to_ticks_u64(1), 1);
        assert_eq!(
            TimestampUnit::Micros.micros_to_ticks_u64(i64::MAX),
            i64::MAX.cast_unsigned()
        );
        // Nanos scales exactly by 1_000 up to u64::MAX / 1_000 (~584.94 years).
        assert_eq!(TimestampUnit::Nanos.micros_to_ticks_u64(1), 1_000);
        assert_eq!(
            TimestampUnit::Nanos.micros_to_ticks_u64(MICROS_PER_SECOND),
            NANOS_PER_SECOND.cast_unsigned()
        );
        // 300 years in days (109_500 days): exceeds i64::MAX ns, fits in u64 ns.
        let days_300y = 109_500 * MICROS_PER_DAY;
        let expected_300y = 9_460_800_000_000_000_000_u64;
        assert_eq!(
            TimestampUnit::Nanos.micros_to_ticks_u64(days_300y),
            expected_300y
        );
        assert!(expected_300y > i64::MAX.cast_unsigned());

        // Exact u64::MAX / 1_000 boundary vs +1 saturation.
        let max_exact_us = i64::try_from(u64::MAX / 1_000).unwrap();
        assert_eq!(
            TimestampUnit::Nanos.micros_to_ticks_u64(max_exact_us),
            18_446_744_073_709_551_000
        );
        assert_eq!(
            TimestampUnit::Nanos.micros_to_ticks_u64(max_exact_us + 1),
            u64::MAX
        );
        assert_eq!(TimestampUnit::Nanos.micros_to_ticks_u64(i64::MAX), u64::MAX);
    }

    #[test]
    fn test_timestamp_unit_combine_monoid() {
        assert_eq!(
            TimestampUnit::Micros.combine(TimestampUnit::Micros),
            TimestampUnit::Micros
        );
        assert_eq!(
            TimestampUnit::Micros.combine(TimestampUnit::Nanos),
            TimestampUnit::Nanos
        );
        assert_eq!(
            TimestampUnit::Nanos.combine(TimestampUnit::Micros),
            TimestampUnit::Nanos
        );
        assert_eq!(
            TimestampUnit::Nanos.combine(TimestampUnit::Nanos),
            TimestampUnit::Nanos
        );
    }

    #[test]
    fn test_date_days_to_micros_range_and_infinities() {
        // Epoch, 1600-01-01, 2300-01-01, 9999-12-31.
        assert_eq!(date_days_to_micros(0), Some(0));
        assert_eq!(
            date_days_to_micros(-135_140),
            Some(-135_140_i64 * MICROS_PER_DAY)
        );
        assert_eq!(
            date_days_to_micros(120_530),
            Some(120_530_i64 * MICROS_PER_DAY)
        );
        assert_eq!(
            date_days_to_micros(2_932_896),
            Some(2_932_896_i64 * MICROS_PER_DAY)
        );
        // DuckDB ±infinity sentinels (±i32::MAX -> ±i64::MAX).
        assert_eq!(
            date_days_to_micros(DATE_INFINITY_DAYS),
            Some(TIMESTAMP_INFINITY)
        );
        assert_eq!(
            date_days_to_micros(DATE_NEGATIVE_INFINITY_DAYS),
            Some(TIMESTAMP_NEGATIVE_INFINITY)
        );
        // i32::MIN is NOT -infinity; it is a finite date past TIMESTAMP's range.
        assert_eq!(date_days_to_micros(i32::MIN), None);
        // Exact finite bounds (±106_751_991 days fit; ±106_751_992 overflow).
        let max_days = i32::try_from(i64::MAX / MICROS_PER_DAY).unwrap();
        assert_eq!(max_days, 106_751_991);
        assert_eq!(
            date_days_to_micros(max_days),
            Some(i64::from(max_days) * MICROS_PER_DAY)
        );
        assert_eq!(
            date_days_to_micros(-max_days),
            Some(i64::from(-max_days) * MICROS_PER_DAY)
        );
        assert_eq!(date_days_to_micros(max_days + 1), None);
        assert_eq!(date_days_to_micros(-max_days - 1), None);
    }

    #[test]
    fn test_timestamp_s_and_ms_to_micros_range_and_infinities() {
        assert_eq!(DATE_INFINITY_DAYS, i32::MAX);
        assert_eq!(DATE_NEGATIVE_INFINITY_DAYS, -i32::MAX);
        assert_eq!(TIMESTAMP_INFINITY, i64::MAX);
        assert_eq!(TIMESTAMP_NEGATIVE_INFINITY, -i64::MAX);
        // TIMESTAMP_S: epoch, year 2300, ±infinity, finite bounds, i64::MIN.
        assert_eq!(timestamp_s_to_micros(0), Some(0));
        let year_2300_s = 120_530_i64 * 86_400;
        assert_eq!(
            timestamp_s_to_micros(year_2300_s),
            Some(year_2300_s * MICROS_PER_SECOND)
        );
        assert_eq!(
            timestamp_s_to_micros(TIMESTAMP_INFINITY),
            Some(TIMESTAMP_INFINITY)
        );
        assert_eq!(
            timestamp_s_to_micros(TIMESTAMP_NEGATIVE_INFINITY),
            Some(TIMESTAMP_NEGATIVE_INFINITY)
        );
        assert_eq!(timestamp_s_to_micros(i64::MIN), None);
        let max_s = i64::MAX / MICROS_PER_SECOND;
        assert_eq!(
            timestamp_s_to_micros(max_s),
            Some(max_s * MICROS_PER_SECOND)
        );
        assert_eq!(
            timestamp_s_to_micros(-max_s),
            Some(-max_s * MICROS_PER_SECOND)
        );
        assert_eq!(timestamp_s_to_micros(max_s + 1), None);
        assert_eq!(timestamp_s_to_micros(-max_s - 1), None);

        // TIMESTAMP_MS: epoch, year 2300, ±infinity, finite bounds, i64::MIN.
        assert_eq!(timestamp_ms_to_micros(0), Some(0));
        let year_2300_millis = year_2300_s * 1_000 + 123;
        assert_eq!(
            timestamp_ms_to_micros(year_2300_millis),
            Some(year_2300_millis * MICROS_PER_MILLI)
        );
        assert_eq!(
            timestamp_ms_to_micros(TIMESTAMP_INFINITY),
            Some(TIMESTAMP_INFINITY)
        );
        assert_eq!(
            timestamp_ms_to_micros(TIMESTAMP_NEGATIVE_INFINITY),
            Some(TIMESTAMP_NEGATIVE_INFINITY)
        );
        assert_eq!(timestamp_ms_to_micros(i64::MIN), None);
        let max_millis = i64::MAX / MICROS_PER_MILLI;
        assert_eq!(
            timestamp_ms_to_micros(max_millis),
            Some(max_millis * MICROS_PER_MILLI)
        );
        assert_eq!(
            timestamp_ms_to_micros(-max_millis),
            Some(-max_millis * MICROS_PER_MILLI)
        );
        assert_eq!(timestamp_ms_to_micros(max_millis + 1), None);
        assert_eq!(timestamp_ms_to_micros(-max_millis - 1), None);
    }
}
