//! The .NET string and number semantics the matcher relies on: ordinal case-insensitive comparison and
//! `decimal.TryParse` with `NumberStyles.Number`.

use std::hash::{Hash, Hasher};
use std::str::FromStr;

use rust_decimal::Decimal;

/// Simple (one character to one character) case mapping, as ordinal comparison uses.
fn upper(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_uppercase();
    }
    let mut mapped = c.to_uppercase();
    match (mapped.next(), mapped.next()) {
        (Some(one), None) => one,
        _ => c,
    }
}

pub fn to_lower(s: &str) -> String {
    s.chars()
        .map(|c| {
            let mut mapped = c.to_lowercase();
            match (mapped.next(), mapped.next()) {
                (Some(one), None) => one,
                _ => c,
            }
        })
        .collect()
}

pub fn equals_ci(a: &str, b: &str) -> bool {
    a.chars().map(upper).eq(b.chars().map(upper))
}

pub fn starts_with_ci(value: &str, needle: &str) -> bool {
    let mut chars = value.chars().map(upper);
    needle.chars().map(upper).all(|n| chars.next() == Some(n))
}

pub fn ends_with_ci(value: &str, needle: &str) -> bool {
    let mut chars = value.chars().rev().map(upper);
    needle.chars().rev().map(upper).all(|n| chars.next() == Some(n))
}

pub fn contains_ci(value: &str, needle: &str) -> bool {
    needle.is_empty() || value.char_indices().any(|(at, _)| starts_with_ci(&value[at..], needle))
}

/// A property name hashed and compared ignoring case, without building an upper-cased copy.
pub struct CiKey<S>(pub S);

impl<S: AsRef<str>> Hash for CiKey<S> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for c in self.0.as_ref().chars() {
            upper(c).hash(state);
        }
    }
}

impl<S: AsRef<str>> PartialEq for CiKey<S> {
    fn eq(&self, other: &Self) -> bool {
        equals_ci(self.0.as_ref(), other.0.as_ref())
    }
}

impl<S: AsRef<str>> Eq for CiKey<S> {}

/// White space, a sign before or after, group separators in the integer part and one decimal point.
pub fn parse_decimal(s: &str) -> Option<Decimal> {
    let mut s = s.trim_matches(|c| matches!(c, ' ' | '\t'..='\r' | '\0'));
    let mut negative = false;
    if let Some(rest) = s.strip_prefix(['-', '+']) {
        negative = s.starts_with('-');
        s = rest;
    } else if let Some(rest) = s.strip_suffix(['-', '+']) {
        negative = s.ends_with('-');
        s = rest;
    }
    let mut clean = String::with_capacity(s.len() + 1);
    if negative {
        clean.push('-');
    }
    let (mut digits, mut point) = (false, false);
    for c in s.chars() {
        match c {
            '0'..='9' => digits = true,
            '.' if !point => point = true,
            ',' if digits && !point => continue,
            _ => return None,
        }
        clean.push(c);
    }
    if !digits {
        return None;
    }
    if clean.ends_with('.') {
        clean.pop();
    }
    if clean.starts_with('.') || clean.starts_with("-.") {
        clean.insert(clean.find('.').unwrap_or(0), '0');
    }
    Decimal::from_str(&clean).ok()
}

/// `JsonElement.GetDecimal`: the text of a JSON number, exponent allowed.
pub fn json_decimal(raw: &str) -> Option<Decimal> {
    match raw.find(['e', 'E']) {
        None => Decimal::from_str(raw).ok(),
        Some(_) => Decimal::from_scientific(raw).ok(),
    }
}
