//! The stored document. Only its envelope is read into fields; `dataToMatch` and `matchFragment` stay as the JSON
//! that was sent.

use std::sync::Arc;

use chrono::{DateTime, NaiveDate, NaiveDateTime};

use crate::json::{Doc, Elem, Encoder, Kind, write, write_str};

/// Why a body or a stored document cannot be read: 400 or 500, as the .NET service answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unreadable {
    Invalid,
    Incomplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    Unspecified,
    Utc,
    /// Written with an offset: held as UTC, the container's local time.
    Offset,
}

/// A .NET `DateTime`.
#[derive(Debug, Clone, Copy)]
pub struct Stamp {
    pub at: NaiveDateTime,
    pub zone: Zone,
}

impl Stamp {
    pub fn utc(at: NaiveDateTime) -> Self {
        Stamp { at, zone: Zone::Utc }
    }

    pub fn min() -> Self {
        let at = NaiveDate::from_ymd_opt(1, 1, 1).and_then(|d| d.and_hms_opt(0, 0, 0)).unwrap_or_default();
        Stamp { at, zone: Zone::Unspecified }
    }

    pub fn parse(s: &str) -> Option<Self> {
        if s.len() == 10 {
            let at = NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?.and_hms_opt(0, 0, 0)?;
            return Some(Stamp { at, zone: Zone::Unspecified });
        }
        if s.as_bytes().get(10) != Some(&b'T') {
            return None;
        }
        let naive = |s: &str| {
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"].iter().find_map(|f| NaiveDateTime::parse_from_str(s, f).ok())
        };
        if let Some(utc) = s.strip_suffix('Z') {
            return naive(utc).map(Stamp::utc);
        }
        match naive(s) {
            Some(at) => Some(Stamp { at, zone: Zone::Unspecified }),
            None => {
                let date = DateTime::parse_from_rfc3339(s).ok()?;
                Some(Stamp { at: date.naive_utc(), zone: Zone::Offset })
            }
        }
    }

    fn seconds(&self) -> String {
        self.at.format("%Y-%m-%dT%H:%M:%S").to_string()
    }

    fn ticks(&self) -> u32 {
        self.at.and_utc().timestamp_subsec_nanos() / 100
    }

    fn suffix(&self) -> &'static str {
        match self.zone {
            Zone::Unspecified => "",
            Zone::Utc => "Z",
            Zone::Offset => "+00:00",
        }
    }

    /// As `System.Text.Json` writes it: no trailing zeros in the fraction.
    pub fn json(&self) -> String {
        let fraction = match self.ticks() {
            0 => String::new(),
            ticks => format!(".{}", format!("{ticks:07}").trim_end_matches('0')),
        };
        format!("{}{fraction}{}", self.seconds(), self.suffix())
    }

    /// .NET's `o` format.
    pub fn round_trip(&self) -> String {
        format!("{}.{:07}{}", self.seconds(), self.ticks(), self.suffix())
    }
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub name: Option<String>,
    pub data_to_match: Doc,
    pub match_fragment: Doc,
    pub created_at: Stamp,
    pub group: Option<String>,
    pub tags: Option<Vec<Option<String>>>,
    pub expires_at: Option<Stamp>,
}

#[derive(Debug, Clone)]
pub struct Template {
    pub rules: Vec<Arc<Rule>>,
    pub aggregation_field: Option<String>,
    pub changed_by: Option<String>,
    pub updated_at: Stamp,
}

/// Property lookup as the .NET "web" defaults bind: any case, the last one wins.
pub fn member<'a>(object: Elem<'a>, name: &str) -> Option<Elem<'a>> {
    object.members().filter(|(k, _)| k.str().is_some_and(|k| k.eq_ignore_ascii_case(name))).last().map(|(_, v)| v)
}

pub fn object(value: Elem<'_>) -> Result<Elem<'_>, Unreadable> {
    if value.kind() == Kind::Object { Ok(value) } else { Err(Unreadable::Invalid) }
}

pub fn string(value: Option<Elem<'_>>) -> Result<Option<String>, Unreadable> {
    match value {
        None => Ok(None),
        Some(v) if v.kind() == Kind::Null => Ok(None),
        Some(v) => v.str().map(|s| Some(s.into_owned())).ok_or(Unreadable::Invalid),
    }
}

fn stamp(value: Elem<'_>) -> Result<Stamp, Unreadable> {
    value.str().and_then(|s| Stamp::parse(&s)).ok_or(Unreadable::Invalid)
}

/// `dataToMatch` and `matchFragment` must both be objects: absent fails as a crash, anything else as a bad request.
fn json_object(value: Option<Elem<'_>>) -> Result<Doc, Unreadable> {
    let value = object(value.ok_or(Unreadable::Incomplete)?)?;
    Doc::parse(value.raw()).ok_or(Unreadable::Invalid)
}

impl Rule {
    pub fn read(value: Elem<'_>) -> Result<Rule, Unreadable> {
        let value = object(value)?;
        let tags = match member(value, "tags") {
            Some(tags) if tags.kind() == Kind::Array => {
                Some(tags.elements().map(|t| string(Some(t))).collect::<Result<_, _>>()?)
            }
            Some(tags) if tags.kind() != Kind::Null => return Err(Unreadable::Invalid),
            _ => None,
        };
        let expires_at = match member(value, "expiresAt") {
            Some(v) if v.kind() != Kind::Null => Some(stamp(v)?),
            _ => None,
        };
        Ok(Rule {
            name: string(member(value, "name"))?,
            created_at: member(value, "createdAt").map(stamp).transpose()?.unwrap_or_else(Stamp::min),
            group: string(member(value, "group"))?,
            tags,
            expires_at,
            data_to_match: json_object(member(value, "dataToMatch"))?,
            match_fragment: json_object(member(value, "matchFragment"))?,
        })
    }

    pub fn is_expired(&self, now: NaiveDateTime) -> bool {
        self.expires_at.is_some_and(|e| e.at <= now)
    }

    /// Byte for byte what `System.Text.Json` writes: rule and group ETags hash it.
    pub fn write(&self, out: &mut String, encoder: Encoder) {
        out.push_str("{\"name\":");
        optional(out, self.name.as_deref(), encoder);
        out.push_str(",\"dataToMatch\":");
        write(out, self.data_to_match.root(), encoder);
        out.push_str(",\"matchFragment\":");
        write(out, self.match_fragment.root(), encoder);
        out.push_str(",\"createdAt\":");
        write_str(out, &self.created_at.json(), Encoder::Relaxed);
        if let Some(group) = &self.group {
            out.push_str(",\"group\":");
            write_str(out, group, encoder);
        }
        if let Some(tags) = &self.tags {
            out.push_str(",\"tags\":");
            array(out, tags, |out, tag| optional(out, tag.as_deref(), encoder));
        }
        if let Some(expires) = &self.expires_at {
            out.push_str(",\"expiresAt\":");
            // .NET writes a date unescaped under either encoder, its '+' included.
            write_str(out, &expires.json(), Encoder::Relaxed);
        }
        out.push('}');
    }
}

pub fn optional(out: &mut String, value: Option<&str>, encoder: Encoder) {
    match value {
        Some(value) => write_str(out, value, encoder),
        None => out.push_str("null"),
    }
}

pub fn array<T>(out: &mut String, items: impl IntoIterator<Item = T>, mut each: impl FnMut(&mut String, T)) {
    out.push('[');
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        each(out, item);
    }
    out.push(']');
}

pub fn rules(out: &mut String, rules: &[Arc<Rule>], encoder: Encoder) {
    array(out, rules, |out, rule| rule.write(out, encoder));
}

impl Template {
    /// The rules of a JSON array; a null entry crashes the .NET service.
    pub fn read_rules(value: Elem<'_>) -> Result<Vec<Arc<Rule>>, Unreadable> {
        if value.kind() != Kind::Array {
            return Err(Unreadable::Invalid);
        }
        value
            .elements()
            .map(|rule| match rule.kind() {
                Kind::Null => Err(Unreadable::Incomplete),
                _ => Rule::read(rule).map(Arc::new),
            })
            .collect()
    }

    pub fn read(value: Elem<'_>, now: NaiveDateTime) -> Result<Template, Unreadable> {
        let value = object(value)?;
        let rules = match member(value, "templates") {
            Some(v) if v.kind() != Kind::Null => Self::read_rules(v)?,
            _ => return Err(Unreadable::Incomplete),
        };
        Ok(Template {
            rules,
            aggregation_field: string(member(value, "aggregationField"))?,
            changed_by: match member(value, "changedBy") {
                None => Some("Unknown".into()),
                found => string(found)?,
            },
            updated_at: member(value, "updatedAt").map(stamp).transpose()?.unwrap_or_else(|| Stamp::utc(now)),
        })
    }

    pub fn write(&self, out: &mut String, encoder: Encoder) {
        out.push_str("{\"templates\":");
        rules(out, &self.rules, encoder);
        out.push_str(",\"aggregationField\":");
        optional(out, self.aggregation_field.as_deref(), encoder);
        out.push_str(",\"changedBy\":");
        optional(out, self.changed_by.as_deref(), encoder);
        out.push_str(",\"updatedAt\":");
        write_str(out, &self.updated_at.json(), Encoder::Relaxed);
        out.push('}');
    }

    pub fn json(&self, encoder: Encoder) -> String {
        let mut out = String::new();
        self.write(&mut out, encoder);
        out
    }
}
