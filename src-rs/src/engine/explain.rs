//! Why each rule matched or did not: a debug endpoint, so a separate walk that records every step.

use chrono::NaiveDateTime;

use super::condition::MatchError;
use super::merge::Plan;
use super::{Compiled, CompiledRule, Event};
use crate::json::{Elem, Encoder, Kind, to_string, write_str};
use crate::model::array;

struct Condition<'r> {
    field: &'r str,
    expression: &'r str,
    required: bool,
    status: &'static str,
    reason: String,
}

fn truncate(text: String) -> String {
    match text.char_indices().nth(200) {
        Some((at, _)) => format!("{}...", &text[..at]),
        None => text,
    }
}

fn describe(value: Elem<'_>) -> String {
    truncate(value.raw().to_string())
}

/// Stops at the first failing condition, as matching does, and reports the rest as not evaluated.
fn conditions<'r>(rule: &'r CompiledRule, event: &Event<'_>) -> (bool, Vec<Condition<'r>>) {
    let (mut failed, mut have_match) = (false, false);
    let mut results = Vec::with_capacity(rule.conditions.len());
    for entry in &rule.conditions {
        let (field, expression) = (entry.field.as_str(), entry.expression.as_str());
        let (status, reason) = if failed {
            ("notEvaluated", "an earlier condition already failed the rule".to_string())
        } else {
            match event.property(field) {
                Err(error) => ("error", error),
                Ok(None) if entry.required => {
                    ("absent", format!("'{field}' is absent from the event, and the condition is required"))
                }
                Ok(None) => (
                    "skipped",
                    format!("'{field}' is absent, and the condition is not required (v2 evaluates loosely by default)"),
                ),
                Ok(Some(value)) => match entry.condition.evaluate(value) {
                    Ok(true) => ("passed", format!("'{field}' = {} satisfies {expression}", describe(value))),
                    Ok(false) => ("failed", format!("'{field}' = {} does not satisfy {expression}", describe(value))),
                    Err(error) => ("error", error),
                },
            }
        };
        failed |= matches!(status, "error" | "absent" | "failed");
        have_match |= status == "passed";
        results.push(Condition { field, expression, required: entry.required, status, reason });
    }
    (!failed && (rule.conditions.is_empty() || have_match), results)
}

fn tokens(out: &mut String, rule: &CompiledRule, data: Elem<'_>) {
    array(out, &rule.tokens, |out, token| {
        let found = if token.path == "root" {
            Some(data)
        } else {
            token
                .segments
                .iter()
                .try_fold(data, |element, segment| element.get(segment).filter(|v| v.kind() != Kind::Null))
                .filter(|v| v.kind() != Kind::Null)
        };
        out.push_str("{\"key\":");
        string(out, &token.key);
        out.push_str(",\"objectKey\":");
        crate::model::optional(out, token.object_key.as_deref(), Encoder::Relaxed);
        out.push_str(",\"path\":");
        string(out, &token.path);
        out.push_str(&format!(",\"resolved\":{},\"value\":", found.is_some()));
        match found {
            Some(value) => string(out, &describe(value)),
            None => out.push_str("null"),
        }
        out.push('}');
    });
}

fn string(out: &mut String, value: &str) {
    write_str(out, value, Encoder::Relaxed);
}

/// The plan re-written with the response encoder.
fn result(plan: &Plan<'_>) -> Result<String, MatchError> {
    let mut strict = String::new();
    plan.write(&mut strict);
    let index = crate::json::parse(&strict).ok_or("the merged result is too deep")?;
    Ok(to_string(index.root(&strict), Encoder::Relaxed))
}

pub fn explain(
    template_id: &str,
    version: i64,
    compiled: &Compiled,
    data: Elem<'_>,
    now: NaiveDateTime,
) -> Result<String, MatchError> {
    let event = Event::new(data);
    let mut plan = Plan::default();
    let mut out = String::from("{\"templateId\":");
    string(&mut out, template_id);
    out.push_str(&format!(",\"version\":{version},\"rules\":["));
    for (i, rule) in compiled.rules.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"name\":");
        crate::model::optional(&mut out, rule.source.name.as_deref(), Encoder::Relaxed);

        let expired = rule.source.expires_at.filter(|_| rule.source.is_expired(now));
        let (matched, evaluated) = match expired {
            Some(_) => (false, Vec::new()),
            None => conditions(rule, &event),
        };
        out.push_str(&format!(",\"matched\":{matched},\"note\":"));
        match expired {
            Some(at) => string(&mut out, &format!("expired: expiresAt {} has passed", at.round_trip())),
            None => out.push_str("null"),
        }
        out.push_str(",\"conditions\":");
        array(&mut out, evaluated, |out, c| {
            out.push_str("{\"field\":");
            string(out, c.field);
            out.push_str(",\"expression\":");
            string(out, c.expression);
            out.push_str(&format!(",\"required\":{},\"status\":\"{}\",\"reason\":", c.required, c.status));
            string(out, &c.reason);
            out.push('}');
        });
        out.push_str(",\"tokens\":");
        if matched {
            tokens(&mut out, rule, data);
            let fragment = rule.source.match_fragment.root();
            plan.merge(fragment, &rule.tokens, data, compiled.aggregation_field.as_deref())?;
            out.push_str(",\"cumulativeResult\":");
            out.push_str(&result(&plan)?);
        } else {
            out.push_str("[],\"cumulativeResult\":null");
        }
        out.push('}');
    }
    out.push_str("],\"result\":");
    out.push_str(&result(&plan)?);
    out.push('}');
    Ok(out)
}
