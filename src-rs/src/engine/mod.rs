//! A document compiled for serving, and the walk over its rules.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::sync::Arc;

use chrono::NaiveDateTime;

pub mod compile;
pub mod condition;
pub mod explain;
pub mod merge;
pub mod text;

use crate::json::{Elem, Kind};
use crate::model::{Rule, Template};
use condition::{Condition, MatchError};
use merge::Plan;
use text::CiKey;

pub struct CompiledRule {
    pub source: Arc<Rule>,
    pub conditions: Vec<compile::Entry>,
    pub tokens: Vec<compile::Token>,
}

pub struct Compiled {
    pub rules: Vec<CompiledRule>,
    pub aggregation_field: Option<String>,
}

pub fn compile_rule(rule: &Arc<Rule>) -> Result<CompiledRule, String> {
    Ok(CompiledRule {
        conditions: compile::conditions(rule.data_to_match.root())?,
        tokens: compile::tokens(rule.match_fragment.root()),
        source: rule.clone(),
    })
}

pub fn compile(template: &Template) -> Result<Compiled, String> {
    Ok(Compiled {
        rules: template.rules.iter().map(compile_rule).collect::<Result<_, _>>()?,
        aggregation_field: template.aggregation_field.clone(),
    })
}

/// Every rule that cannot be served, by name and reason.
pub fn validate(rules: &[Arc<Rule>]) -> Vec<(String, String)> {
    let mut errors = Vec::new();
    if rules.is_empty() {
        errors.push(("(document)".into(), "no templates found - ensure JSON has a 'templates' array".into()));
    }
    for rule in rules {
        let name = rule.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| "(unnamed)".into());
        let conditions = match compile::conditions(rule.data_to_match.root()) {
            Ok(conditions) => conditions,
            Err(reason) => {
                errors.push((name, reason));
                continue;
            }
        };
        for entry in conditions {
            let field = &entry.field;
            match &entry.condition {
                Condition::Unsupported(kind) => errors
                    .push((name.clone(), format!("condition on '{field}' has an unsupported value kind {kind:?}"))),
                Condition::String(matcher) => {
                    if let Some(error) = matcher.operand_error() {
                        errors.push((name.clone(), format!("condition on '{field}' has a bad operand: {error}")));
                    }
                }
                _ => {}
            }
        }
    }
    errors
}

type Index<'a> = HashMap<CiKey<std::borrow::Cow<'a, str>>, Option<Elem<'a>>>;

/// One case-insensitive property index per posted event, built on first use and shared by every condition.
pub struct Event<'a> {
    pub data: Elem<'a>,
    index: OnceCell<Index<'a>>,
}

impl<'a> Event<'a> {
    pub fn new(data: Elem<'a>) -> Self {
        Event { data, index: OnceCell::new() }
    }

    pub fn property(&self, name: &str) -> Result<Option<Elem<'a>>, MatchError> {
        if self.data.kind() != Kind::Object {
            return Err(format!(
                "The requested operation requires an element of type 'Object', but the target element has type '{:?}'.",
                self.data.kind()
            ));
        }
        let index = self.index.get_or_init(|| {
            let mut index = Index::new();
            for (key, value) in self.data.members().filter(|(_, v)| v.kind() != Kind::Null) {
                let key = CiKey(key.str().unwrap_or_default());
                // `None` marks two names differing only in case, which is an error to read.
                index.entry(key).and_modify(|found| *found = None).or_insert(Some(value));
            }
            index
        });
        // The key type borrows from the event, so the name is matched through a borrowed copy of the same shape.
        let found: Option<&Option<Elem<'a>>> = index.get(&CiKey(std::borrow::Cow::Owned(name.to_string())));
        match found {
            Some(Some(value)) => Ok(Some(*value)),
            Some(None) => Err("Sequence contains more than one matching element".into()),
            None => Ok(None),
        }
    }
}

impl CompiledRule {
    /// Every present condition must pass and at least one must have been present; no conditions match anything.
    pub fn matches(&self, event: &Event<'_>) -> Result<bool, MatchError> {
        let mut evaluated = self.conditions.is_empty();
        for entry in &self.conditions {
            match event.property(&entry.field)? {
                None if entry.required => return Ok(false),
                None => continue,
                Some(value) => {
                    if !entry.condition.evaluate(value)? {
                        return Ok(false);
                    }
                    evaluated = true;
                }
            }
        }
        Ok(evaluated)
    }
}

impl Compiled {
    pub fn evaluate<'a>(&'a self, data: Elem<'a>, now: NaiveDateTime) -> Result<Plan<'a>, MatchError> {
        let event = Event::new(data);
        let mut plan = Plan::default();
        for rule in &self.rules {
            if rule.source.is_expired(now) || !rule.matches(&event)? {
                continue;
            }
            let fragment = rule.source.match_fragment.root();
            plan.merge(fragment, &rule.tokens, data, self.aggregation_field.as_deref())?;
        }
        Ok(plan)
    }
}
