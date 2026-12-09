// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! Recursive descent parser for sequence match pattern strings.
//!
//! Parses patterns like `(?1).*(?2)(?t>=3600)(?3)` into a structured AST
//! that the executor matches against event streams.

use std::borrow::Cow;
use std::fmt;

/// A single step in a compiled pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternStep {
    /// Match an event where condition N (0-indexed internally) is true.
    Condition(usize),
    /// Match zero or more events (any conditions). Corresponds to `.*`.
    AnyEvents,
    /// Match exactly one event (any conditions). Corresponds to `.`.
    OneEvent,
    /// Time constraint relative to the previous matched event.
    /// The duration is in seconds (matching `ClickHouse` semantics).
    TimeConstraint(TimeOp, i64),
}

/// Comparison operator for time constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeOp {
    /// `>=`
    Gte,
    /// `<=`
    Lte,
    /// `>`
    Gt,
    /// `<`
    Lt,
    /// `==`
    Eq,
    /// `!=`
    Ne,
}

impl TimeOp {
    /// Evaluates the time constraint: `elapsed_seconds <op> threshold`.
    #[must_use]
    pub const fn evaluate(self, elapsed_seconds: i64, threshold: i64) -> bool {
        match self {
            Self::Gte => elapsed_seconds >= threshold,
            Self::Lte => elapsed_seconds <= threshold,
            Self::Gt => elapsed_seconds > threshold,
            Self::Lt => elapsed_seconds < threshold,
            Self::Eq => elapsed_seconds == threshold,
            Self::Ne => elapsed_seconds != threshold,
        }
    }
}

/// A compiled pattern ready for execution.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CompiledPattern {
    /// Ordered steps that events must match.
    pub steps: Vec<PatternStep>,
}

impl CompiledPattern {
    /// The highest condition number `N` referenced by a `(?N)` step
    /// (1-based), or `None` if the pattern has no condition step.
    #[must_use]
    pub fn max_condition(&self) -> Option<usize> {
        self.steps
            .iter()
            .filter_map(|s| match s {
                PatternStep::Condition(idx) => Some(idx + 1),
                _ => None,
            })
            .max()
    }
}

/// Maximum number of steps in a pattern (after collapsing `.*.*`).
///
/// The general matcher's working memory is bounded by the step count; real
/// patterns are far shorter.
pub const MAX_PATTERN_STEPS: usize = 1024;

/// Maximum raw byte length of a pattern string (64 KiB).
///
/// Caps input size before scanning so multi-megabyte whitespace or digit-padded
/// pattern strings cannot waste CPU in `parse_pattern`.
pub const MAX_PATTERN_BYTES: usize = 65_536;

/// Error returned when pattern parsing or matching fails.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PatternError {
    /// Human-readable error message (`Cow::Borrowed` for static OOM messages
    /// so reporting memory exhaustion never allocates on the heap).
    pub message: Cow<'static, str>,
    /// Position in the input string where the error occurred.
    pub position: usize,
}

impl PatternError {
    /// Sentinel position for errors that are not tied to a position in the
    /// pattern string (the executor's out-of-memory error uses it, and the
    /// test-only reference matcher's exploration-budget error did).
    pub const NO_POSITION: usize = usize::MAX;
}

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.position == Self::NO_POSITION {
            write!(f, "pattern error: {}", self.message)
        } else {
            write!(
                f,
                "pattern error at position {}: {}",
                self.position, self.message
            )
        }
    }
}

impl std::error::Error for PatternError {}

/// Parses a pattern string into a [`CompiledPattern`].
///
/// # Errors
///
/// Returns [`PatternError`] if the pattern string is malformed.
///
/// # Examples
///
/// ```
/// use behavioral::pattern::parser::parse_pattern;
///
/// let pattern = parse_pattern("(?1).*(?2)").unwrap();
/// assert_eq!(pattern.steps.len(), 3);
/// ```
pub fn parse_pattern(input: &str) -> Result<CompiledPattern, PatternError> {
    if input.len() > MAX_PATTERN_BYTES {
        return Err(PatternError {
            message: Cow::Owned(format!(
                "pattern exceeds maximum length of {MAX_PATTERN_BYTES} bytes"
            )),
            position: MAX_PATTERN_BYTES,
        });
    }
    let mut parser = Parser::new(input);
    let steps = parser.parse()?;
    if steps.is_empty() {
        return Err(PatternError {
            message: Cow::Borrowed("empty pattern"),
            position: 0,
        });
    }
    Ok(CompiledPattern { steps })
}

struct Parser<'a> {
    text: &'a str,
    input: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    const fn new(input: &'a str) -> Self {
        Self {
            text: input,
            input: input.as_bytes(),
            pos: 0,
        }
    }

    /// The character at the current position, for error messages. The
    /// parser only steps over ASCII bytes, so `pos` is a character boundary
    /// and a multi-byte character is reported whole (not as its first byte).
    fn current_char(&self) -> char {
        self.text
            .get(self.pos..)
            .and_then(|rest| rest.chars().next())
            .unwrap_or(char::REPLACEMENT_CHARACTER)
    }

    fn parse(&mut self) -> Result<Vec<PatternStep>, PatternError> {
        let mut steps = Vec::new();
        while self.pos < self.input.len() {
            self.skip_whitespace();
            if self.pos >= self.input.len() {
                break;
            }
            let start = self.pos;
            let step = self.parse_step()?;
            // Collapse consecutive `.*` steps: `.*.*` matches exactly the
            // same event sequences as `.*`. Normalizing here keeps such
            // patterns on the fast paths.
            if step == PatternStep::AnyEvents && steps.last() == Some(&PatternStep::AnyEvents) {
                continue;
            }
            // A time constraint is measured from the last event consumed by
            // a `(?N)` or `.` step; before any such step it has nothing to
            // measure from. (ClickHouse measures it from whichever event its
            // implicit leading `.*` happens to be at.)
            if matches!(step, PatternStep::TimeConstraint(..))
                && !steps
                    .iter()
                    .any(|s| matches!(s, PatternStep::Condition(_) | PatternStep::OneEvent))
            {
                return Err(PatternError {
                    message: Cow::Borrowed(
                        "time constraint must follow an event condition `(?N)` or `.`",
                    ),
                    position: start,
                });
            }
            if steps.len() == MAX_PATTERN_STEPS {
                return Err(PatternError {
                    message: Cow::Owned(format!("pattern has more than {MAX_PATTERN_STEPS} steps")),
                    position: start,
                });
            }
            steps.push(step);
        }
        Ok(steps)
    }

    fn parse_step(&mut self) -> Result<PatternStep, PatternError> {
        match self.peek() {
            Some(b'(') => self.parse_group(),
            Some(b'.') => self.parse_dot(),
            Some(_) => Err(PatternError {
                message: Cow::Owned(format!("unexpected character '{}'", self.current_char())),
                position: self.pos,
            }),
            None => Err(PatternError {
                message: Cow::Borrowed("unexpected end of pattern"),
                position: self.pos,
            }),
        }
    }

    fn parse_group(&mut self) -> Result<PatternStep, PatternError> {
        self.expect(b'(')?;
        self.expect(b'?')?;

        match self.peek() {
            Some(b't') => self.parse_time_constraint(),
            Some(c) if c.is_ascii_digit() => self.parse_condition(),
            Some(_) => Err(PatternError {
                message: Cow::Owned(format!(
                    "expected digit or 't' after '(?', got '{}'",
                    self.current_char()
                )),
                position: self.pos,
            }),
            None => Err(PatternError {
                message: Cow::Borrowed("unexpected end of pattern after '(?'"),
                position: self.pos,
            }),
        }
    }

    fn parse_condition(&mut self) -> Result<PatternStep, PatternError> {
        let start = self.pos;
        let num = self.parse_number()?;
        self.expect(b')')?;
        if num == 0 {
            return Err(PatternError {
                message: Cow::Borrowed("condition index must be >= 1 (1-indexed)"),
                position: start,
            });
        }
        let max_cond = crate::common::event::MAX_EVENT_CONDITIONS;
        if num > max_cond as u64 {
            return Err(PatternError {
                message: Cow::Owned(format!("condition index {num} exceeds maximum {max_cond}")),
                position: start,
            });
        }
        // Convert from 1-indexed (user-facing) to 0-indexed (internal).
        // `num <= MAX_EVENT_CONDITIONS (32)` always fits in `usize`.
        let idx = usize::try_from(num - 1).expect("condition index <= 32 fits in usize");
        Ok(PatternStep::Condition(idx))
    }

    fn parse_time_constraint(&mut self) -> Result<PatternStep, PatternError> {
        self.expect(b't')?;
        let op = self.parse_time_op()?;
        let number_pos = self.pos;
        let raw = self.parse_number()?;
        // An unchecked `as i64` would wrap values in (i64::MAX, u64::MAX]
        // to negative thresholds, silently inverting the constraint.
        let seconds = i64::try_from(raw).map_err(|_| PatternError {
            message: Cow::Owned(format!(
                "time constraint {raw} exceeds maximum {}",
                i64::MAX
            )),
            position: number_pos,
        })?;
        self.expect(b')')?;
        Ok(PatternStep::TimeConstraint(op, seconds))
    }

    fn parse_time_op(&mut self) -> Result<TimeOp, PatternError> {
        match (self.peek(), self.peek_at(1)) {
            (Some(b'>'), Some(b'=')) => {
                self.advance();
                self.advance();
                Ok(TimeOp::Gte)
            }
            (Some(b'<'), Some(b'=')) => {
                self.advance();
                self.advance();
                Ok(TimeOp::Lte)
            }
            (Some(b'='), Some(b'=')) => {
                self.advance();
                self.advance();
                Ok(TimeOp::Eq)
            }
            (Some(b'!'), Some(b'=')) => {
                self.advance();
                self.advance();
                Ok(TimeOp::Ne)
            }
            (Some(b'>'), _) => {
                self.advance();
                Ok(TimeOp::Gt)
            }
            (Some(b'<'), _) => {
                self.advance();
                Ok(TimeOp::Lt)
            }
            _ => Err(PatternError {
                message: Cow::Borrowed(
                    "expected comparison operator (>=, <=, >, <, ==, !=) after '(?t'",
                ),
                position: self.pos,
            }),
        }
    }

    fn parse_dot(&mut self) -> Result<PatternStep, PatternError> {
        self.expect(b'.')?;
        if self.peek() == Some(b'*') {
            self.advance();
            Ok(PatternStep::AnyEvents)
        } else {
            Ok(PatternStep::OneEvent)
        }
    }

    fn parse_number(&mut self) -> Result<u64, PatternError> {
        let start = self.pos;
        let mut num: u64 = 0;
        let mut digits = 0;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                num = num
                    .checked_mul(10)
                    .and_then(|n| n.checked_add(u64::from(c - b'0')))
                    .ok_or(PatternError {
                        message: Cow::Borrowed("number overflow in pattern"),
                        position: start,
                    })?;
                digits += 1;
                self.advance();
            } else {
                break;
            }
        }
        if digits == 0 {
            return Err(PatternError {
                message: Cow::Borrowed("expected number"),
                position: self.pos,
            });
        }
        Ok(num)
    }

    fn skip_whitespace(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_ascii_whitespace() {
                self.advance();
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.input.get(self.pos + offset).copied()
    }

    fn advance(&mut self) {
        self.pos += 1;
    }

    fn expect(&mut self, expected: u8) -> Result<(), PatternError> {
        match self.peek() {
            Some(c) if c == expected => {
                self.advance();
                Ok(())
            }
            Some(_) => Err(PatternError {
                message: Cow::Owned(format!(
                    "expected '{}', got '{}'",
                    char::from(expected),
                    self.current_char()
                )),
                position: self.pos,
            }),
            None => Err(PatternError {
                message: Cow::Owned(format!(
                    "expected '{}', got end of pattern",
                    char::from(expected)
                )),
                position: self.pos,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simple_condition() {
        let p = parse_pattern("(?1)").unwrap();
        assert_eq!(p.steps, vec![PatternStep::Condition(0)]);
    }

    #[test]
    fn test_two_conditions() {
        let p = parse_pattern("(?1)(?2)").unwrap();
        assert_eq!(
            p.steps,
            vec![PatternStep::Condition(0), PatternStep::Condition(1)]
        );
    }

    #[test]
    fn test_wildcard_between() {
        let p = parse_pattern("(?1).*(?2)").unwrap();
        assert_eq!(
            p.steps,
            vec![
                PatternStep::Condition(0),
                PatternStep::AnyEvents,
                PatternStep::Condition(1),
            ]
        );
    }

    #[test]
    fn test_single_event_between() {
        let p = parse_pattern("(?1).(?2)").unwrap();
        assert_eq!(
            p.steps,
            vec![
                PatternStep::Condition(0),
                PatternStep::OneEvent,
                PatternStep::Condition(1),
            ]
        );
    }

    #[test]
    fn test_time_constraint() {
        let p = parse_pattern("(?1)(?t>=3600)(?2)").unwrap();
        assert_eq!(
            p.steps,
            vec![
                PatternStep::Condition(0),
                PatternStep::TimeConstraint(TimeOp::Gte, 3600),
                PatternStep::Condition(1),
            ]
        );
    }

    #[test]
    fn test_all_time_ops() {
        for (op_str, op) in &[
            (">=", TimeOp::Gte),
            ("<=", TimeOp::Lte),
            (">", TimeOp::Gt),
            ("<", TimeOp::Lt),
            ("==", TimeOp::Eq),
            ("!=", TimeOp::Ne),
        ] {
            let pat = format!("(?1)(?t{op_str}100)(?2)");
            let p = parse_pattern(&pat).unwrap();
            assert_eq!(
                p.steps[1],
                PatternStep::TimeConstraint(*op, 100),
                "failed for operator {op_str}"
            );
        }
    }

    #[test]
    fn test_complex_pattern() {
        let p = parse_pattern("(?1).*(?2).*(?3)(?4)").unwrap();
        assert_eq!(p.steps.len(), 6);
        assert_eq!(p.steps[0], PatternStep::Condition(0));
        assert_eq!(p.steps[1], PatternStep::AnyEvents);
        assert_eq!(p.steps[2], PatternStep::Condition(1));
        assert_eq!(p.steps[3], PatternStep::AnyEvents);
        assert_eq!(p.steps[4], PatternStep::Condition(2));
        assert_eq!(p.steps[5], PatternStep::Condition(3));
    }

    #[test]
    fn test_condition_zero_rejected() {
        let err = parse_pattern("(?0)").unwrap_err();
        assert!(err.message.contains("must be >= 1"));
    }

    #[test]
    fn test_empty_pattern_rejected() {
        let err = parse_pattern("").unwrap_err();
        assert!(err.message.contains("empty"));
    }

    #[test]
    fn test_whitespace_tolerance() {
        let p = parse_pattern(" (?1) .* (?2) ").unwrap();
        assert_eq!(p.steps.len(), 3);
    }

    #[test]
    fn test_invalid_character() {
        let err = parse_pattern("(?1)x(?2)").unwrap_err();
        assert!(err.message.contains("unexpected character"));
    }

    #[test]
    fn test_unclosed_group() {
        let err = parse_pattern("(?1").unwrap_err();
        assert!(err.message.contains("expected ')'"));
    }

    #[test]
    fn test_multi_digit_condition() {
        let p = parse_pattern("(?12)").unwrap();
        assert_eq!(p.steps, vec![PatternStep::Condition(11)]); // 12 -> 0-indexed 11
    }

    #[test]
    fn test_time_op_evaluate() {
        assert!(TimeOp::Gte.evaluate(10, 10));
        assert!(TimeOp::Gte.evaluate(11, 10));
        assert!(!TimeOp::Gte.evaluate(9, 10));

        assert!(TimeOp::Lte.evaluate(10, 10));
        assert!(TimeOp::Lte.evaluate(9, 10));
        assert!(!TimeOp::Lte.evaluate(11, 10));

        assert!(TimeOp::Gt.evaluate(11, 10));
        assert!(!TimeOp::Gt.evaluate(10, 10));

        assert!(TimeOp::Lt.evaluate(9, 10));
        assert!(!TimeOp::Lt.evaluate(10, 10));

        assert!(TimeOp::Eq.evaluate(10, 10));
        assert!(!TimeOp::Eq.evaluate(11, 10));

        assert!(TimeOp::Ne.evaluate(11, 10));
        assert!(!TimeOp::Ne.evaluate(10, 10));
    }

    #[test]
    fn test_number_overflow() {
        // Very large number should produce an error, not panic
        let err = parse_pattern("(?99999999999999999999999)").unwrap_err();
        assert!(err.message.contains("overflow"));
    }

    #[test]
    fn test_just_dot() {
        let p = parse_pattern(".").unwrap();
        assert_eq!(p.steps, vec![PatternStep::OneEvent]);
    }

    #[test]
    fn test_just_dot_star() {
        let p = parse_pattern(".*").unwrap();
        assert_eq!(p.steps, vec![PatternStep::AnyEvents]);
    }

    #[test]
    fn test_whitespace_only_rejected() {
        let err = parse_pattern("   ").unwrap_err();
        assert!(err.message.contains("empty"));
    }

    #[test]
    fn test_missing_question_mark() {
        let err = parse_pattern("(1)").unwrap_err();
        assert!(err.message.contains("expected '?'"));
    }

    #[test]
    fn test_invalid_after_question_mark() {
        let err = parse_pattern("(?x)").unwrap_err();
        assert!(err.message.contains("expected digit or 't'"));
    }

    #[test]
    fn test_time_constraint_missing_operator() {
        let err = parse_pattern("(?t100)").unwrap_err();
        assert!(err.message.contains("expected comparison operator"));
    }

    #[test]
    fn test_time_constraint_missing_number() {
        let err = parse_pattern("(?t>=)").unwrap_err();
        assert!(err.message.contains("expected number"));
    }

    #[test]
    fn test_pattern_error_display() {
        let err = PatternError {
            message: Cow::Borrowed("test error"),
            position: 5,
        };
        assert_eq!(err.to_string(), "pattern error at position 5: test error");
    }

    #[test]
    fn test_pattern_error_is_std_error() {
        let err = PatternError {
            message: Cow::Borrowed("test"),
            position: 0,
        };
        // Ensure PatternError implements std::error::Error
        let _: &dyn std::error::Error = &err;
    }
}

#[cfg(test)]
mod normalization_tests {
    use super::*;

    #[test]
    fn test_consecutive_wildcards_collapse() {
        let p = parse_pattern("(?1).*.*.*.*(?2)").unwrap();
        assert_eq!(
            p.steps,
            vec![
                PatternStep::Condition(0),
                PatternStep::AnyEvents,
                PatternStep::Condition(1),
            ],
            ".*.* must collapse to a single .*"
        );
    }

    #[test]
    fn test_wildcards_separated_by_steps_do_not_collapse() {
        let p = parse_pattern("(?1).*.(?2).*(?3)").unwrap();
        assert_eq!(
            p.steps,
            vec![
                PatternStep::Condition(0),
                PatternStep::AnyEvents,
                PatternStep::OneEvent,
                PatternStep::Condition(1),
                PatternStep::AnyEvents,
                PatternStep::Condition(2),
            ]
        );
    }
}

#[cfg(test)]
mod overflow_tests {
    use super::*;

    #[test]
    fn test_time_constraint_at_i64_max_parses() {
        let pattern = format!("(?1)(?t>={})(?2)", i64::MAX);
        assert!(parse_pattern(&pattern).is_ok());
    }

    #[test]
    fn test_time_constraint_over_i64_max_rejected() {
        // u64::MAX > i64::MAX: an unchecked `as i64` would wrap to -1.
        let pattern = format!("(?1)(?t>={})(?2)", u64::MAX);
        let err = parse_pattern(&pattern).unwrap_err();
        assert!(
            err.message.contains("exceeds maximum"),
            "actual: {}",
            err.message
        );
        assert_eq!(err.position, 9, "position points at the number");
    }

    #[test]
    fn test_time_constraint_over_u32_max_parses_for_wasm32_parity() {
        // WASM-1: values > u32::MAX must parse identically on 32-bit and 64-bit.
        let pattern = "(?1)(?t>=5000000000)(?2)";
        let compiled = parse_pattern(pattern).unwrap();
        assert_eq!(
            compiled.steps[1],
            PatternStep::TimeConstraint(TimeOp::Gte, 5_000_000_000)
        );
    }

    #[test]
    fn test_condition_over_max_rejected() {
        let err = parse_pattern("(?33)").unwrap_err();
        assert!(err.message.contains("exceeds maximum"), "{err}");
    }

    #[test]
    fn test_raw_pattern_byte_limit_enforced() {
        let too_long = " ".repeat(MAX_PATTERN_BYTES + 1);
        let err = parse_pattern(&too_long).unwrap_err();
        assert!(err.message.contains("exceeds maximum length"), "{err}");
    }
}

#[cfg(test)]
mod step_limit_tests {
    use super::*;

    #[test]
    fn pattern_at_the_step_limit_parses() {
        let pattern = "(?1)".repeat(MAX_PATTERN_STEPS);
        assert_eq!(
            parse_pattern(&pattern).unwrap().steps.len(),
            MAX_PATTERN_STEPS
        );
    }

    #[test]
    fn pattern_over_the_step_limit_is_rejected() {
        let pattern = "(?1)".repeat(MAX_PATTERN_STEPS + 1);
        let err = parse_pattern(&pattern).unwrap_err();
        assert!(err.message.contains("more than 1024 steps"), "{err}");
        assert_eq!(err.position, 4 * MAX_PATTERN_STEPS);
    }

    #[test]
    fn collapsed_wildcards_do_not_count_toward_the_limit() {
        let pattern = format!("{}(?1)", ".*".repeat(5 * MAX_PATTERN_STEPS));
        assert_eq!(parse_pattern(&pattern).unwrap().steps.len(), 2);
    }
}

#[cfg(test)]
mod max_condition_tests {
    use super::*;

    /// `max_condition` is the highest 1-based condition referenced, which
    /// the FFI checks against the number of condition columns.
    #[test]
    fn max_condition_is_highest_referenced_condition() {
        let max = |p: &str| parse_pattern(p).unwrap().max_condition();
        assert_eq!(max("(?1)"), Some(1));
        assert_eq!(max("(?3).*(?1)"), Some(3));
        assert_eq!(max("(?2)(?t<5)(?7)."), Some(7));
        assert_eq!(max(".*"), None);
        assert_eq!(max("."), None);
    }
}

#[cfg(test)]
mod error_text_tests {
    use super::*;

    /// A multi-byte character is named whole in the error, not as the Latin-1
    /// reading of its first byte (`'é'` used to print as `'Ã'`).
    #[test]
    fn non_ascii_character_is_reported_whole() {
        let err = parse_pattern("(?1)é(?2)").unwrap_err();
        assert!(err.message.contains("'é'"), "{err}");
        assert_eq!(err.position, 4);
        let err = parse_pattern("(?\u{ff11})").unwrap_err();
        assert!(err.message.contains("'\u{ff11}'"), "{err}");
    }
}

#[cfg(test)]
mod fuzz_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(5000))]

        /// The pattern text is user input: whatever it holds, parsing returns
        /// a value (a pattern or a positioned error) and never panics. The
        /// alphabet is the pattern syntax plus multi-byte characters, which
        /// is where byte-offset slicing goes wrong.
        #[test]
        fn pattern_syntax_soup_never_panics(text in "[()?t<>=!.* 0-9a-z\u{e9}\u{4e2d}\u{1f600}]{0,48}") {
            let _ = parse_pattern(&text);
        }

        #[test]
        fn arbitrary_text_never_panics(text in any::<String>()) {
            let _ = parse_pattern(&text);
        }

        /// Huge numbers in `(?N)` and `(?t..N)` are rejected, not wrapped.
        #[test]
        fn huge_numbers_never_panic(digits in "[0-9]{1,40}") {
            let _ = parse_pattern(&format!("(?{digits})"));
            let _ = parse_pattern(&format!("(?1)(?t>={digits})(?2)"));
        }
    }
}
