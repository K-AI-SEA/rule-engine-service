//! One `dataToMatch` entry with its operator parsed once, at compile time.

use std::borrow::Cow;
use std::collections::HashSet;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use rust_decimal::Decimal;

use super::text::{self, parse_decimal};
use crate::json::{Elem, Kind};

/// Why a request cannot be answered: the .NET service throws and answers 500.
pub type MatchError = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operator {
    LessThan,
    GreaterThan,
    Equal,
}

impl Operator {
    pub fn symbol(self) -> &'static str {
        match self {
            Operator::LessThan => "<",
            Operator::GreaterThan => ">",
            Operator::Equal => "==",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Wildcard {
    None,
    EndsWith,
    StartsWith,
    Contains,
}

#[derive(Debug)]
enum Operand {
    Number(Option<Decimal>),
    Ago(Result<i64, String>),
}

/// The parsed form of a string condition (`AUS`, `!AUS`, `Racing-*`, `<{ago(12h)}`, `>1.5`).
#[derive(Debug)]
pub struct StringMatcher {
    raw: String,
    negation: Option<String>,
    numeric: Option<(Operator, Operand)>,
    fallback: Wildcard,
    needle: String,
}

impl StringMatcher {
    fn plain(raw: String, fallback: Wildcard, needle: String) -> Self {
        StringMatcher { raw, negation: None, numeric: None, fallback, needle }
    }

    pub fn parse(raw: &str) -> Self {
        let mut matcher = Self::plain(raw.to_string(), Wildcard::None, String::new());
        if raw.is_empty() {
            return matcher;
        }
        if let Some(rest) = raw.strip_prefix('!') {
            matcher.negation = Some(rest.to_string());
            return matcher;
        }
        let numeric = [(Operator::LessThan, "<"), (Operator::GreaterThan, ">"), (Operator::Equal, "==")]
            .into_iter()
            .find_map(|(op, symbol)| Some((op, raw.strip_prefix(symbol)?)));
        matcher.numeric = numeric.map(|(op, text)| (op, operand(text)));

        // A numeric condition falls back to this when the event value is not a number.
        if !raw.contains('*') {
            return matcher;
        }
        let mut needle = raw;
        let start = needle.starts_with('*');
        let end = needle.ends_with('*');
        if start {
            needle = &needle[1..];
        }
        if end && needle.chars().count() > 1 {
            needle = &needle[..needle.len() - 1];
        }
        matcher.needle = needle.to_string();
        matcher.fallback = match (start, end) {
            (true, false) => Wildcard::EndsWith,
            (false, true) => Wildcard::StartsWith,
            _ => Wildcard::Contains,
        };
        matcher
    }

    // The JsonLogic frontend carries the operator in the node, so its operand is always a literal.
    pub fn equality(value: &str) -> Self {
        Self::plain(value.to_string(), Wildcard::None, String::new())
    }

    pub fn negation(value: &str) -> Self {
        let mut matcher = Self::plain(format!("!{value}"), Wildcard::None, String::new());
        matcher.negation = Some(value.to_string());
        matcher
    }

    pub fn wildcard(kind: Wildcard, needle: &str) -> Self {
        let raw = match (needle.is_empty(), kind) {
            (true, _) => "*".to_string(),
            (false, Wildcard::StartsWith) => format!("{needle}*"),
            (false, Wildcard::EndsWith) => format!("*{needle}"),
            (false, _) => format!("*{needle}*"),
        };
        Self::plain(raw, kind, needle.to_string())
    }

    pub fn numeric(op: Operator, text: &str) -> Self {
        let mut matcher = Self::plain(format!("{}{text}", op.symbol()), Wildcard::None, String::new());
        matcher.numeric = Some((op, operand(text)));
        matcher
    }

    /// The problem with an `ago()` operand, which PUT reports and evaluation throws.
    pub fn operand_error(&self) -> Option<&str> {
        match &self.numeric {
            Some((_, Operand::Ago(Err(error)))) => Some(error),
            _ => None,
        }
    }

    pub fn matches(&self, data: &str) -> Result<bool, MatchError> {
        if self.raw.is_empty() || data.is_empty() {
            return Ok(false);
        }
        if let Some(needle) = &self.negation {
            return Ok(!text::equals_ci(needle, data));
        }
        if self.numeric.is_some() {
            if let Some(number) = parse_decimal(data) {
                return self.matches_number(number);
            }
            if self.raw.contains("ago")
                && let Some(seconds) = unix_seconds(data)
            {
                return self.matches_number(Decimal::from(seconds));
            }
        }
        Ok(match self.fallback {
            Wildcard::EndsWith => text::ends_with_ci(data, &self.needle),
            Wildcard::StartsWith => text::starts_with_ci(data, &self.needle),
            Wildcard::Contains => text::contains_ci(data, &self.needle),
            Wildcard::None => text::equals_ci(&self.raw, data),
        })
    }

    pub fn matches_number(&self, data: Decimal) -> Result<bool, MatchError> {
        let Some((op, operand)) = &self.numeric else {
            return Ok(false);
        };
        let expected = match operand {
            // `ago(1h)` is one hour in the past.
            Operand::Ago(offset) => Decimal::from(Utc::now().timestamp() - offset.clone()?),
            Operand::Number(Some(number)) => *number,
            Operand::Number(None) => return Ok(false),
        };
        Ok(match op {
            Operator::LessThan => data < expected,
            Operator::GreaterThan => data > expected,
            Operator::Equal => data == expected,
        })
    }
}

fn operand(text: &str) -> Operand {
    if text.contains("{ago(") { Operand::Ago(ago_seconds(text)) } else { Operand::Number(parse_decimal(text)) }
}

/// The text between the first `{` and its matching `}`.
pub fn nested(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let (mut end, mut depth) = (None, 0);
    for (at, c) in s[start + 1..].char_indices() {
        if c == '}' {
            end = Some(start + 1 + at);
            if depth == 0 {
                break;
            }
            depth -= 1;
        } else if c == '{' {
            depth += 1;
        }
    }
    end.map(|end| &s[start + 1..end])
}

fn ago_seconds(text: &str) -> Result<i64, String> {
    const INVALID: &str = "Invalid ago must be dhm eg ago(4d)";
    let inner = nested(text).ok_or(INVALID)?.replace("ago(", "").replace(')', "");
    let unit = match inner.chars().last() {
        Some('d') => 24 * 3600,
        Some('h') => 3600,
        Some('m') => 60,
        _ => return Err(INVALID.into()),
    };
    let count = text.get(5..text.len().saturating_sub(3)).ok_or(INVALID)?.trim();
    let count: i64 = count.parse().map_err(|_| format!("The input string '{count}' was not in a correct format."))?;
    count.checked_mul(unit).ok_or_else(|| INVALID.into())
}

/// The date forms an event carries; one without an offset is read as UTC, the container's local time.
fn unix_seconds(data: &str) -> Option<i64> {
    let data = data.trim();
    if let Ok(date) = DateTime::parse_from_rfc3339(data) {
        return Some(date.timestamp());
    }
    for format in ["%Y-%m-%d %H:%M:%S%.f%:z", "%Y-%m-%dT%H:%M%:z", "%Y-%m-%d %H:%M:%S %:z"] {
        if let Ok(date) = DateTime::parse_from_str(data, format) {
            return Some(date.timestamp());
        }
    }
    let naive = data.strip_suffix('Z').unwrap_or(data);
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M", "%m/%d/%Y %H:%M:%S"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(naive, f).ok())
        .or_else(|| {
            ["%Y-%m-%d", "%m/%d/%Y", "%Y/%m/%d"]
                .iter()
                .find_map(|f| NaiveDate::parse_from_str(naive, f).ok())
                .and_then(|d| d.and_hms_opt(0, 0, 0))
        })
        .map(|d| d.and_utc().timestamp())
}

#[derive(Debug)]
pub enum Condition {
    Always,
    /// A value kind with no operator, kept so that PUT can name it.
    Unsupported(Kind),
    String(StringMatcher),
    Array(ArrayCondition),
    Boolean(bool),
}

#[derive(Debug)]
pub struct ArrayCondition {
    len: usize,
    /// The elements before the first one that is not a string: membership is tried in order.
    exact: HashSet<String>,
    lowered: HashSet<String>,
    /// The first element that is not a string.
    bad: Option<Kind>,
}

impl ArrayCondition {
    pub fn new(values: Elem<'_>) -> Self {
        let mut condition = ArrayCondition { len: 0, exact: HashSet::new(), lowered: HashSet::new(), bad: None };
        for element in values.elements() {
            condition.len += 1;
            match element.str() {
                Some(value) if condition.bad.is_none() => {
                    condition.lowered.insert(text::to_lower(&value));
                    condition.exact.insert(value.into_owned());
                }
                Some(_) => {}
                None => {
                    condition.bad.get_or_insert(element.kind());
                }
            }
        }
        condition
    }
}

fn bad_array() -> MatchError {
    "Bad format or null in Array Exception".into()
}

/// The message of `JsonElement`'s typed getters.
fn wrong_type(wanted: &str, found: Kind) -> MatchError {
    format!(
        "The requested operation requires an element of type '{wanted}', but the target element has type '{found:?}'."
    )
}

/// `GetString` on an array element: a null is the matcher's own error, another kind the getter's.
fn element_string<'a>(element: Elem<'a>, null: impl FnOnce() -> MatchError) -> Result<Cow<'a, str>, MatchError> {
    match element.kind() {
        Kind::Null => Err(null()),
        kind => element.str().ok_or_else(|| wrong_type("String", kind)),
    }
}

impl Condition {
    /// Evaluates against a present, non-null event property.
    pub fn evaluate(&self, value: Elem<'_>) -> Result<bool, MatchError> {
        let kind = value.kind();
        let unsupported = |template: &str| Err(format!("{template}match{kind:?}"));
        match self {
            Condition::Always => Ok(true),
            Condition::Unsupported(template) => unsupported(&format!("{template:?}")),
            Condition::String(matcher) => match kind {
                Kind::String => matcher.matches(&value.str().unwrap_or_default()),
                // Ordinal membership of the condition's text: no operators.
                Kind::Array => {
                    for element in value.elements() {
                        if element_string(element, String::new)? == matcher.raw.as_str() {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
                Kind::Number => {
                    matcher.matches_number(text::json_decimal(value.raw()).ok_or("number is not a decimal")?)
                }
                _ => unsupported("String"),
            },
            // Against an event array: a case-insensitive intersection. Against a string: ordinal membership.
            Condition::Array(array) => match kind {
                Kind::Array => {
                    let values: Result<Vec<_>, _> = value.elements().map(|e| element_string(e, bad_array)).collect();
                    let values = values?;
                    match array.bad {
                        Some(Kind::Null) => return Err(bad_array()),
                        Some(kind) => return Err(wrong_type("String", kind)),
                        None => {}
                    }
                    Ok(array.len == 0 || values.iter().any(|v| array.lowered.contains(&text::to_lower(v))))
                }
                Kind::String => {
                    let found = array.exact.contains(value.str().unwrap_or_default().as_ref());
                    match array.bad {
                        Some(Kind::Null) if !found => Err(String::new()),
                        Some(kind) if !found => Err(wrong_type("String", kind)),
                        _ => Ok(found),
                    }
                }
                Kind::Null => Ok(false),
                other => Err(wrong_type("String", other)),
            },
            Condition::Boolean(expected) => match kind {
                Kind::String => StringMatcher::parse(if *expected { "true" } else { "false" })
                    .matches(&value.str().unwrap_or_default()),
                Kind::True => Ok(*expected),
                Kind::False => Ok(!*expected),
                other => Err(wrong_type("Boolean", other)),
            },
        }
    }
}
