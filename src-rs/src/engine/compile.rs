//! Compiles the two `dataToMatch` forms, flat `{field: condition}` and JsonLogic, and the `{path}` tokens of a
//! match fragment.

use super::condition::{ArrayCondition, Condition, Operator, StringMatcher, Wildcard, nested};
use crate::json::{Elem, Encoder, Kind, to_string};

#[derive(Debug)]
pub struct Entry {
    pub field: String,
    /// The condition as stored, for explain only.
    pub expression: String,
    pub condition: Condition,
    /// A required condition fails the rule when the event lacks its field, instead of being skipped.
    pub required: bool,
}

#[derive(Debug)]
pub struct Token {
    pub key: String,
    pub object_key: Option<String>,
    pub path: String,
    pub segments: Vec<String>,
}

const OPERATORS: [&str; 12] =
    ["and", "or", "!", "==ci", "==", "<", ">", "startsWith", "endsWith", "contains", "some", "required"];

pub fn conditions(data_to_match: Elem<'_>) -> Result<Vec<Entry>, String> {
    if data_to_match.kind() != Kind::Object {
        return Err("dataToMatch must be an object".into());
    }
    let mut members = data_to_match.members();
    let json_logic = match (members.next(), members.next()) {
        (Some((key, _)), None) => OPERATORS.contains(&key.str().unwrap_or_default().as_ref()),
        _ => false,
    };
    if !json_logic {
        return Ok(data_to_match.members().map(|(k, v)| flat(k.str().unwrap_or_default().into_owned(), v)).collect());
    }
    match data_to_match.get("and") {
        Some(clauses) if clauses.kind() == Kind::Array => clauses.elements().map(clause).collect(),
        Some(_) => Err("'and' takes an array of clauses".into()),
        None => Ok(vec![clause(data_to_match)?]),
    }
}

fn flat(field: String, mut value: Elem<'_>) -> Entry {
    let mut required = false;
    if value.kind() == Kind::Object
        && let Some(inner) = value.get("value")
    {
        required = value.get("required").is_some_and(|flag| flag.kind() == Kind::True);
        value = inner;
    }
    let condition = match value.kind() {
        Kind::String => Condition::String(StringMatcher::parse(&value.str().unwrap_or_default())),
        Kind::Array => Condition::Array(ArrayCondition::new(value)),
        other => literal(other),
    };
    Entry { field, expression: to_string(value, Encoder::Strict), condition, required }
}

fn literal(kind: Kind) -> Condition {
    match kind {
        Kind::Null => Condition::Always,
        Kind::True => Condition::Boolean(true),
        Kind::False => Condition::Boolean(false),
        other => Condition::Unsupported(other),
    }
}

/// `{"required": [clause]}` marks one clause fail-if-absent.
fn clause(node: Elem<'_>) -> Result<Entry, String> {
    let mut target = node;
    let mut required = false;
    if node.kind() == Kind::Object
        && let Ok(("required", inner)) = single(node).as_ref().map(|(op, args)| (op.as_str(), *args))
    {
        required = true;
        let mut elements = inner.elements();
        target = match (elements.next(), elements.next()) {
            (Some(only), None) => only,
            _ => inner,
        };
    }
    let (field, condition) = operator(target)?;
    Ok(Entry { field, expression: to_string(target, Encoder::Strict), condition, required })
}

/// Every JsonLogic node is a one-key object: `{"<operator>": <args>}`.
fn single(node: Elem<'_>) -> Result<(String, Elem<'_>), String> {
    if node.kind() != Kind::Object {
        return Err("expected a JsonLogic node object".into());
    }
    let mut members = node.members();
    match (members.next(), members.next()) {
        (Some((op, args)), None) => Ok((op.str().unwrap_or_default().into_owned(), args)),
        _ => Err("a JsonLogic node must have exactly one operator".into()),
    }
}

fn pair(args: Elem<'_>) -> Option<(Elem<'_>, Elem<'_>)> {
    let mut elements = args.elements();
    match (elements.next(), elements.next(), elements.next()) {
        (Some(a), Some(b), None) => Some((a, b)),
        _ => None,
    }
}

/// The `[{"var":"field"}, operand]` shape every binary operator takes.
fn field_and_operand<'a>(args: Elem<'a>, op: &str) -> Result<(String, Elem<'a>), String> {
    let (var, operand) = pair(args).ok_or_else(|| format!("'{op}' takes [{{\"var\": \"field\"}}, operand]"))?;
    let (var_op, name) = single(var)?;
    if var_op != "var" {
        return Err(format!("'{op}' reads its field through {{\"var\": \"field\"}}"));
    }
    match name.str() {
        Some(name) if !name.is_empty() => Ok((name.into_owned(), operand)),
        _ => Err("'var' takes a non-empty field name".into()),
    }
}

fn operator(node: Elem<'_>) -> Result<(String, Condition), String> {
    let (op, args) = single(node)?;
    match op.as_str() {
        "==ci" => {
            let (field, operand) = field_and_operand(args, "==ci")?;
            let condition = match operand.str() {
                Some(value) => Condition::String(StringMatcher::equality(&value)),
                None => literal(operand.kind()),
            };
            Ok((field, condition))
        }
        "!" => negation(args),
        "startsWith" => wildcard(args, Wildcard::StartsWith),
        "endsWith" => wildcard(args, Wildcard::EndsWith),
        "contains" => wildcard(args, Wildcard::Contains),
        "<" => numeric(args, Operator::LessThan, "LessThan"),
        ">" => numeric(args, Operator::GreaterThan, "GreaterThan"),
        "==" => numeric(args, Operator::Equal, "Equal"),
        "some" => some(args),
        "or" => Err("'or' is not supported yet - conditions are conjunctive".into()),
        _ => Err(format!("unknown JsonLogic operator '{op}'")),
    }
}

fn negation(args: Elem<'_>) -> Result<(String, Condition), String> {
    let inner = if args.kind() == Kind::Array {
        let mut elements = args.elements();
        match (elements.next(), elements.next()) {
            (Some(only), None) => only,
            _ => return Err("'!' takes exactly one clause".into()),
        }
    } else {
        args
    };
    let (op, inner_args) = single(inner)?;
    if op != "==ci" {
        return Err(format!("'!' only negates '==ci', not '{op}'"));
    }
    let (field, operand) = field_and_operand(inner_args, "==ci")?;
    let value = operand.str().ok_or("'!' only negates a string operand")?;
    Ok((field, Condition::String(StringMatcher::negation(&value))))
}

fn wildcard(args: Elem<'_>, kind: Wildcard) -> Result<(String, Condition), String> {
    let (field, operand) = field_and_operand(args, &format!("{kind:?}"))?;
    let needle = operand.str().ok_or_else(|| format!("'{kind:?}' takes a string needle"))?;
    Ok((field, Condition::String(StringMatcher::wildcard(kind, &needle))))
}

fn numeric(args: Elem<'_>, op: Operator, name: &str) -> Result<(String, Condition), String> {
    let (field, operand) = field_and_operand(args, name)?;
    let text = match operand.kind() {
        Kind::Number => operand.raw().to_string(),
        Kind::Object => ago_text(operand)?,
        _ => return Err(format!("'{name}' takes a number or an 'ago' operand")),
    };
    Ok((field, Condition::String(StringMatcher::numeric(op, &text))))
}

fn ago_text(operand: Elem<'_>) -> Result<String, String> {
    let (op, args) = single(operand)?;
    if op != "ago" {
        return Err(format!("expected an 'ago' operand, found '{op}'"));
    }
    let (count, unit) = pair(args).ok_or("'ago' takes [count, unit]")?;
    match (count.kind(), unit.str()) {
        (Kind::Number, Some(unit)) => Ok(format!("{{ago({}{unit})}}", count.raw())),
        _ => Err("'ago' takes a numeric count and a string unit".into()),
    }
}

/// `{"some":[{"var":"field"},{"in":[{"var":""},["a","b"]]}]}`: array intersection.
fn some(args: Elem<'_>) -> Result<(String, Condition), String> {
    let (field, test) = field_and_operand(args, "some")?;
    let (op, in_args) = single(test)?;
    if op != "in" {
        return Err(format!("'some' takes an 'in' test, not '{op}'"));
    }
    let (scope, values) = pair(in_args).ok_or("'in' takes [value, array]")?;
    let (scope_op, scope_arg) = single(scope)?;
    if scope_op != "var" || scope_arg.str().is_none_or(|s| !s.is_empty()) {
        return Err("'in' inside 'some' must test the iteration variable {\"var\": \"\"}".into());
    }
    if values.kind() != Kind::Array {
        return Err("'in' takes an array of values".into());
    }
    Ok((field, Condition::Array(ArrayCondition::new(values))))
}

/// Tokens at the top level and one object deep. `ago(...)` is not a path.
pub fn tokens(fragment: Elem<'_>) -> Vec<Token> {
    let token = |key: &str, object_key: Option<&str>, value: Elem<'_>| {
        let value = value.str()?;
        let path = nested(&value).filter(|p| !p.is_empty() && !p.starts_with("ago("))?;
        Some(Token {
            key: key.to_string(),
            object_key: object_key.map(str::to_string),
            path: path.to_string(),
            segments: path.split('.').filter(|s| !s.is_empty()).map(str::to_string).collect(),
        })
    };
    let mut found = Vec::new();
    for (key, value) in fragment.members() {
        let key = key.str().unwrap_or_default();
        found.extend(token(&key, None, value));
        for (inner_key, inner) in value.members() {
            found.extend(token(&key, Some(&inner_key.str().unwrap_or_default()), inner));
        }
    }
    found
}
