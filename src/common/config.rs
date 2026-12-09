// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! Checks for configuration arguments that must be constant within a group.
//!
//! Arguments such as a `sequence_*` pattern or a `window_funnel` window are
//! read per row, but one group can only use one value. Taking the first value
//! a partial state happened to see made the result (and whether an invalid
//! later value raised an error) depend on row order and on how `DuckDB`
//! split the group across threads. A group with two different non-`NULL`
//! values is an error instead; every update and combine compares values, so
//! some comparison always sees both and the error does not depend on order.

/// The error for a group that has two different values of a configuration
/// argument. The values are listed in sorted order so the message does not
/// depend on which one arrived first.
#[must_use]
pub fn conflict_message(function: &str, argument: &str, a: &str, b: &str) -> String {
    let (first, second) = if a <= b { (a, b) } else { (b, a) };
    format!(
        "{function}: the {argument} argument must be the same for every row of a \
         group, but one group has both {first} and {second}"
    )
}

/// The error for an `INTERVAL` argument that is not a fixed span of time.
///
/// An interval is rejected when it has months (28-31 days) or its total does
/// not fit in 64-bit microseconds. `months` is the interval's month component,
/// which picks the explanation.
#[must_use]
pub fn invalid_interval_message(function: &str, argument: &str, months: i32) -> String {
    if months == 0 {
        format!(
            "{function}: invalid INTERVAL {argument}: the total must fit in signed 64-bit \
             microseconds"
        )
    } else {
        format!(
            "{function}: invalid INTERVAL {argument}: month-based intervals are ambiguous \
             (28-31 days); use day/hour/minute/second units instead"
        )
    }
}

/// Quotes user-supplied text for an error message, truncating at 60 Unicode
/// scalar values so a megabyte-long invalid argument cannot flood error output.
#[must_use]
pub fn quote_truncated(s: &str) -> String {
    const SHOWN: usize = 60;
    s.char_indices().nth(SHOWN).map_or_else(
        || format!("'{s}'"),
        |(cut, _)| format!("'{}...' ({} bytes)", &s[..cut], s.len()),
    )
}

/// Describes an interval length in microseconds for error messages, e.g.
/// `INTERVAL 3600 seconds` or `INTERVAL -500 microseconds`.
#[must_use]
pub fn describe_micros(us: i64) -> String {
    if us % 1_000_000 == 0 {
        format!("INTERVAL {} seconds", us / 1_000_000)
    } else {
        format!("INTERVAL {us} microseconds")
    }
}

/// The error for a negative `INTERVAL` argument, showing the offending span.
#[must_use]
pub fn negative_interval_message(function: &str, argument: &str, us: i64) -> String {
    format!(
        "{function}: INTERVAL {argument} must be non-negative (got {})",
        describe_micros(us)
    )
}

/// The error for a finite `DATE`, `TIMESTAMP_S`, or `TIMESTAMP_MS` value whose
/// conversion to signed 64-bit microseconds overflows `TIMESTAMP`'s range.
#[must_use]
pub fn timestamp_overflow_message(function: &str, type_name: &str) -> String {
    format!(
        "{function}: {type_name} value is out of TIMESTAMP microsecond range \
         (must fit in signed 64-bit microseconds)"
    )
}

/// Static non-allocating out-of-memory error messages for FFI callbacks.
///
/// Using a static `&'static str` avoids calling `format!(...)` on the heap
/// immediately after `try_reserve` failed due to memory exhaustion.
#[must_use]
pub const fn out_of_memory_static(function: &str) -> &'static str {
    match function.as_bytes() {
        b"window_funnel" => "window_funnel: out of memory while collecting events for one group",
        b"window_funnel_events" => {
            "window_funnel_events: out of memory while collecting events for one group"
        }
        b"sequence_match" => "sequence_match: out of memory while collecting events for one group",
        b"sequence_count" => "sequence_count: out of memory while collecting events for one group",
        b"sequence_match_events" => {
            "sequence_match_events: out of memory while collecting events for one group"
        }
        b"sequence_next_node" => {
            "sequence_next_node: out of memory while collecting events for one group"
        }
        _ => "behavioral: out of memory while collecting events for one group",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_interval_message_names_the_actual_problem() {
        let months = invalid_interval_message("f", "window", 1);
        assert!(months.contains("month-based"), "{months}");
        assert!(!months.contains("64-bit"), "{months}");
        let overflow = invalid_interval_message("f", "gap", 0);
        assert!(overflow.contains("64-bit"), "{overflow}");
        assert!(!overflow.contains("month"), "{overflow}");
    }

    #[test]
    fn conflict_message_does_not_depend_on_argument_order() {
        assert_eq!(
            conflict_message("f", "pattern", "'b'", "'a'"),
            conflict_message("f", "pattern", "'a'", "'b'")
        );
        assert!(conflict_message("f", "pattern", "'b'", "'a'").contains("'a' and 'b'"));
    }

    #[test]
    fn quote_truncated_preserves_short_and_truncates_utf8_safely() {
        assert_eq!(quote_truncated("(?1)(?2)"), "'(?1)(?2)'");
        assert_eq!(quote_truncated(""), "''");
        let exact_60 = "a".repeat(60);
        assert_eq!(quote_truncated(&exact_60), format!("'{exact_60}'"));
        let long = "é".repeat(100);
        let quoted = quote_truncated(&long);
        assert!(
            quoted.starts_with(&format!("'{}...'", "é".repeat(60))),
            "{quoted}"
        );
        assert!(quoted.ends_with("(200 bytes)"), "{quoted}");
    }

    #[test]
    fn describe_micros_and_negative_interval_message_format_cleanly() {
        assert_eq!(describe_micros(0), "INTERVAL 0 seconds");
        assert_eq!(describe_micros(3_600_000_000), "INTERVAL 3600 seconds");
        assert_eq!(describe_micros(-3_600_000_000), "INTERVAL -3600 seconds");
        assert_eq!(describe_micros(-500), "INTERVAL -500 microseconds");
        let msg = negative_interval_message("sessionize", "gap", -60_000_000);
        assert_eq!(
            msg,
            "sessionize: INTERVAL gap must be non-negative (got INTERVAL -60 seconds)"
        );
        let ov = timestamp_overflow_message("window_funnel", "DATE");
        assert!(
            ov.contains("window_funnel: DATE value is out of TIMESTAMP"),
            "{ov}"
        );
    }
}
