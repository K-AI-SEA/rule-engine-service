//! The merged answer as a plan of references into the compiled fragments and the posted event. Nothing is copied or
//! rebuilt: the plan is written straight to the response.

use std::borrow::Cow;
use std::collections::HashMap;

use rust_decimal::Decimal;

use super::compile::Token;
use super::condition::MatchError;
use super::text::json_decimal;
use crate::json::{Elem, Encoder, Kind, to_string, write, write_str};

#[derive(Debug, Clone, Copy)]
enum Value<'a> {
    Json(Elem<'a>),
    /// A substituted number, which is written as .NET writes a `decimal`.
    Number(Decimal),
}

enum Slot<'a> {
    Value(Value<'a>),
    /// An object with `{path}` substitutions, which move to its end.
    Object(Elem<'a>, Vec<(&'a str, Value<'a>)>),
    Array(Vec<Element<'a>>),
}

struct Element<'a> {
    source: Elem<'a>,
    /// Properties later rules replaced or added.
    overlay: Vec<(Cow<'a, str>, Elem<'a>)>,
}

#[derive(Default)]
pub struct Plan<'a> {
    entries: Vec<(Cow<'a, str>, Slot<'a>)>,
    slots: HashMap<Cow<'a, str>, usize>,
}

fn property<'a>(object: Elem<'a>, name: &str) -> Result<Option<Elem<'a>>, MatchError> {
    if object.kind() != Kind::Object {
        return Err("an array element must be an object to be merged".into());
    }
    Ok(object.get(name).filter(|v| v.kind() != Kind::Null))
}

fn text_of(value: Elem<'_>) -> Cow<'_, str> {
    value.str().unwrap_or_else(|| Cow::Owned(to_string(value, Encoder::Strict)))
}

fn from_path<'a>(mut element: Elem<'a>, segments: &[String]) -> Option<Elem<'a>> {
    for segment in segments {
        element = element.get(segment).filter(|v| v.kind() != Kind::Null)?;
    }
    Some(element).filter(|v| v.kind() != Kind::Null)
}

/// The value a token takes from the event; `None` leaves the literal in place.
fn resolve<'a>(token: &Token, event: Elem<'a>) -> Result<Option<Value<'a>>, MatchError> {
    let found = if token.path == "root" { Some(event) } else { from_path(event, &token.segments) };
    Ok(match found.map(|v| (v, v.kind())) {
        Some((value, Kind::Array | Kind::String | Kind::Object)) => Some(Value::Json(value)),
        Some((value, Kind::Number)) => Some(Value::Number(json_decimal(value.raw()).ok_or("number is not a decimal")?)),
        _ => None,
    })
}

impl<'a> Plan<'a> {
    fn set(&mut self, key: Cow<'a, str>, slot: Slot<'a>) {
        match self.slots.get(&key) {
            Some(&at) => self.entries[at].1 = slot,
            None => {
                self.slots.insert(key.clone(), self.entries.len());
                self.entries.push((key, slot));
            }
        }
    }

    pub fn merge(
        &mut self,
        fragment: Elem<'a>,
        tokens: &'a [Token],
        event: Elem<'a>,
        aggregation_field: Option<&str>,
    ) -> Result<(), MatchError> {
        let mut values = Vec::with_capacity(tokens.len());
        for token in tokens {
            values.push(resolve(token, event)?);
        }
        let top_level =
            |key: &str| tokens.iter().zip(&values).any(|(t, v)| t.object_key.is_none() && v.is_some() && t.key == key);
        for (key, literal) in fragment.members() {
            let key = key.str().unwrap_or_default();
            if top_level(&key) {
                continue;
            }
            if literal.kind() == Kind::Object {
                let replacements: Vec<_> = tokens
                    .iter()
                    .zip(&values)
                    .filter(|(t, _)| t.key == key)
                    .filter_map(|(t, v)| Some((t.object_key.as_deref()?, (*v)?)))
                    .collect();
                let slot = if replacements.is_empty() {
                    Slot::Value(Value::Json(literal))
                } else {
                    Slot::Object(literal, replacements)
                };
                self.set(key, slot);
            } else {
                self.merge_value(key, Value::Json(literal), aggregation_field)?;
            }
        }
        for (token, value) in tokens.iter().zip(&values) {
            if let (None, Some(value)) = (&token.object_key, value) {
                self.merge_value(Cow::Borrowed(&token.key), *value, aggregation_field)?;
            }
        }
        Ok(())
    }

    fn merge_value(&mut self, key: Cow<'a, str>, value: Value<'a>, field: Option<&str>) -> Result<(), MatchError> {
        match value {
            Value::Json(json) if json.kind() == Kind::Null => Ok(()),
            Value::Json(json) if json.kind() == Kind::Array => self.merge_array(key, json, field),
            _ => {
                self.set(key, Slot::Value(value));
                Ok(())
            }
        }
    }

    /// Arrays under one key are joined; elements sharing the aggregation field's value become one.
    fn merge_array(&mut self, key: Cow<'a, str>, source: Elem<'a>, field: Option<&str>) -> Result<(), MatchError> {
        let element = |source| Element { source, overlay: Vec::new() };
        let Some(&at) = self.slots.get(&key) else {
            self.set(key, Slot::Array(source.elements().map(element).collect()));
            return Ok(());
        };
        let Slot::Array(entries) = &mut self.entries[at].1 else {
            return Ok(());
        };
        for added in source.elements().filter(|e| e.kind() != Kind::Null) {
            let field = field.ok_or("the template has no aggregationField")?;
            let mut existing = None;
            if let Some(wanted) = property(added, field)?.map(text_of) {
                for (i, entry) in entries.iter().enumerate() {
                    if entry.source.kind() != Kind::Null && entry.lookup(field)?.map(text_of).as_ref() == Some(&wanted)
                    {
                        existing = Some(i);
                        break;
                    }
                }
            }
            let Some(existing) = existing else {
                entries.push(element(added));
                continue;
            };
            for (name, value) in added.members().filter(|(_, v)| v.kind() != Kind::Null) {
                let name = name.str().unwrap_or_default();
                let overlay = &mut entries[existing].overlay;
                match overlay.iter_mut().find(|(k, _)| *k == name) {
                    Some(found) => found.1 = value,
                    None => overlay.push((name, value)),
                }
            }
        }
        Ok(())
    }

    /// Appends the answer as `Utf8JsonWriter` writes it.
    pub fn write(&self, out: &mut String) {
        out.push('{');
        for (i, (key, slot)) in self.entries.iter().enumerate() {
            comma(out, i);
            name(out, key);
            match slot {
                Slot::Value(value) => value.write(out),
                Slot::Object(source, replacements) => {
                    out.push('{');
                    let mut n = 0;
                    for (inner, value) in source.members() {
                        let inner = inner.str().unwrap_or_default();
                        if replacements.iter().any(|(k, _)| *k == inner) {
                            continue;
                        }
                        comma(out, n);
                        n += 1;
                        name(out, &inner);
                        write(out, value, Encoder::Strict);
                    }
                    for (inner, value) in replacements {
                        comma(out, n);
                        n += 1;
                        name(out, inner);
                        value.write(out);
                    }
                    out.push('}');
                }
                Slot::Array(elements) => {
                    out.push('[');
                    for (i, element) in elements.iter().enumerate() {
                        comma(out, i);
                        element.write(out);
                    }
                    out.push(']');
                }
            }
        }
        out.push('}');
    }
}

fn comma(out: &mut String, index: usize) {
    if index > 0 {
        out.push(',');
    }
}

fn name(out: &mut String, key: &str) {
    write_str(out, key, Encoder::Strict);
    out.push(':');
}

impl Value<'_> {
    fn write(self, out: &mut String) {
        match self {
            Value::Json(json) => write(out, json, Encoder::Strict),
            Value::Number(number) => out.push_str(&number.to_string()),
        }
    }
}

impl<'a> Element<'a> {
    fn lookup(&self, field: &str) -> Result<Option<Elem<'a>>, MatchError> {
        match self.overlay.iter().find(|(k, _)| k == field) {
            Some((_, value)) => Ok(Some(*value)),
            None => property(self.source, field),
        }
    }

    fn write(&self, out: &mut String) {
        if self.overlay.is_empty() {
            write(out, self.source, Encoder::Strict);
            return;
        }
        out.push('{');
        let mut n = 0;
        for (key, value) in self.source.members() {
            let key = key.str().unwrap_or_default();
            let value = self.overlay.iter().find(|(k, _)| *k == key).map_or(value, |(_, v)| *v);
            comma(out, n);
            n += 1;
            name(out, &key);
            write(out, value, Encoder::Strict);
        }
        for (key, value) in self.overlay.iter().filter(|(k, _)| self.source.get(k).is_none()) {
            comma(out, n);
            n += 1;
            name(out, key);
            write(out, *value, Encoder::Strict);
        }
        out.push('}');
    }
}
