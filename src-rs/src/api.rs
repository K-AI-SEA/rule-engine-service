//! The HTTP surface: routing, binding and status codes as ASP.NET minimal APIs do them.

use std::convert::Infallible;
use std::sync::Arc;

use bytes::Bytes;
use chrono::Utc;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};

use crate::engine::explain;
use crate::json::{self, Elem, Encoder, Kind, write_str};
use crate::logic::{Logic, Outcome, document_etag, if_match, quote, rule_etag};
use crate::model::{Rule, Template, Unreadable, array, member, object, optional, rules, string};
use crate::store::{Error, Summary};

const MAX_BODY: usize = 30_000_000;
const DEFAULT_LIMIT: i64 = 100;
const MAX_LIMIT: i64 = 1000;
const VERSION_HEADER: &str = "x-template-version";
const OPENAPI: &str = include_str!("openapi.json");

pub type Reply = Response<Full<Bytes>>;

/// A request that ends early: the reply is the error.
type Handled = Result<Reply, Box<Reply>>;

fn empty(status: StatusCode) -> Reply {
    let mut reply = Response::new(Full::default());
    *reply.status_mut() = status;
    reply
}

fn reply(status: StatusCode, content_type: &'static str, body: String) -> Reply {
    let mut reply = Response::new(Full::new(Bytes::from(body)));
    *reply.status_mut() = status;
    reply.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    reply
}

fn ok(body: String) -> Reply {
    reply(StatusCode::OK, "application/json; charset=utf-8", body)
}

fn set(reply: &mut Reply, name: &'static str, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        reply.headers_mut().insert(name, value);
    }
}

fn section(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "15.5.1",
        StatusCode::NOT_FOUND => "15.5.5",
        StatusCode::CONFLICT => "15.5.10",
        _ => "15.5.13",
    }
}

fn problem_start(status: StatusCode, title: &str) -> String {
    let mut body = format!("{{\"type\":\"https://tools.ietf.org/html/rfc9110#section-{}\",\"title\":", section(status));
    write_str(&mut body, title, Encoder::Relaxed);
    body.push_str(&format!(",\"status\":{}", status.as_u16()));
    body
}

fn problem(status: StatusCode, title: &str, detail: &str) -> Reply {
    let mut body = problem_start(status, title);
    body.push_str(",\"detail\":");
    write_str(&mut body, detail, Encoder::Relaxed);
    body.push('}');
    reply(status, "application/problem+json", body)
}

/// One entry per field or rule, its reasons together, in order of first appearance.
fn validation(errors: &[(String, String)]) -> Reply {
    let mut body = problem_start(StatusCode::BAD_REQUEST, "One or more validation errors occurred.");
    body.push_str(",\"errors\":{");
    let mut seen: Vec<&str> = Vec::new();
    for (field, _) in errors {
        if seen.contains(&field.as_str()) {
            continue;
        }
        if !seen.is_empty() {
            body.push(',');
        }
        seen.push(field);
        write_str(&mut body, field, Encoder::Relaxed);
        body.push(':');
        let reasons = errors.iter().filter(|(f, _)| f == field);
        array(&mut body, reasons, |out, (_, reason)| write_str(out, reason, Encoder::Relaxed));
    }
    body.push_str("}}");
    reply(StatusCode::BAD_REQUEST, "application/problem+json", body)
}

fn invalid(field: &str, message: &str) -> Reply {
    validation(&[(field.to_string(), message.to_string())])
}

fn no_template(id: &str) -> Reply {
    problem(StatusCode::NOT_FOUND, "No such template", &format!("no template '{id}'"))
}

fn crashed(error: &str) -> Box<Reply> {
    eprintln!("error: {error}");
    Box::new(empty(StatusCode::INTERNAL_SERVER_ERROR))
}

impl From<Error> for Box<Reply> {
    fn from(error: Error) -> Self {
        crashed(&error.0)
    }
}

impl From<Unreadable> for Box<Reply> {
    fn from(error: Unreadable) -> Self {
        match error {
            Unreadable::Invalid => Box::new(empty(StatusCode::BAD_REQUEST)),
            Unreadable::Incomplete => crashed("the body is missing a required member"),
        }
    }
}

/// The answer to a write.
fn respond(outcome: Outcome, id: &str, body: impl FnOnce(i64) -> Option<String>) -> Reply {
    match outcome {
        Outcome::Ok { version, etag } => {
            let mut reply = body(version).map_or_else(|| empty(StatusCode::NO_CONTENT), ok);
            if let Some(etag) = etag {
                set(&mut reply, "etag", &etag);
            }
            if version > 0 {
                set(&mut reply, VERSION_HEADER, &version.to_string());
            }
            reply
        }
        Outcome::Invalid(errors) => validation(&errors),
        Outcome::NotFound(detail) => {
            let detail = detail.unwrap_or_else(|| format!("no template '{id}'"));
            problem(StatusCode::NOT_FOUND, "Not Found", &detail)
        }
        Outcome::Conflict(None) => problem(
            StatusCode::CONFLICT,
            "Concurrent edit",
            "the template changed while this edit was being applied; retry",
        ),
        Outcome::Conflict(Some(detail)) => problem(StatusCode::CONFLICT, "Conflict", &detail),
        Outcome::PreconditionFailed => problem(
            StatusCode::PRECONDITION_FAILED,
            "Precondition Failed",
            "If-Match does not match the current version",
        ),
    }
}

fn ack(version: i64) -> Option<String> {
    Some(format!("{{\"version\":{version}}}"))
}

fn summaries(list: &[Summary]) -> String {
    let mut body = String::new();
    array(&mut body, list, |out, s| {
        out.push_str(&format!("{{\"version\":{},\"updatedAt\":\"{}\",\"changedBy\":", s.version, s.updated_at.json()));
        optional(out, s.changed_by.as_deref(), Encoder::Relaxed);
        if let Some(groups) = &s.groups {
            out.push_str(",\"groups\":");
            array(out, groups, |out, g| write_str(out, g, Encoder::Relaxed));
        }
        out.push('}');
    });
    body
}

/// A required JSON body: empty or `null` is 400, another content type 415.
async fn body(request: Request<Incoming>) -> Result<String, Box<Reply>> {
    let json_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .is_some_and(|v| v == "application/json" || (v.starts_with("application/") && v.ends_with("+json")));
    let bytes = Limited::new(request.into_body(), MAX_BODY)
        .collect()
        .await
        .map_err(|_| Box::new(empty(StatusCode::PAYLOAD_TOO_LARGE)))?
        .to_bytes();
    if bytes.is_empty() {
        return Err(Box::new(empty(StatusCode::BAD_REQUEST)));
    }
    if !json_type {
        return Err(Box::new(empty(StatusCode::UNSUPPORTED_MEDIA_TYPE)));
    }
    let mut text = String::from_utf8(bytes.into()).map_err(|_| Box::new(empty(StatusCode::BAD_REQUEST)))?;
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    Ok(text)
}

fn parse(text: &str) -> Result<json::Index, Box<Reply>> {
    json::parse(text).ok_or_else(|| Box::new(empty(StatusCode::BAD_REQUEST)))
}

fn read_events(data: Elem<'_>, max: usize) -> Result<Vec<Elem<'_>>, Box<Reply>> {
    let refuse = |message: &str| Box::new(invalid("events", message));
    match data.kind() {
        Kind::Object => Ok(vec![data]),
        Kind::Array => {
            let events: Vec<_> = data.elements().collect();
            if events.is_empty() {
                return Err(refuse("at least one event is required"));
            }
            if events.len() > max {
                return Err(refuse(&format!("at most {max} events per request")));
            }
            Ok(events)
        }
        _ => Err(refuse("the body must be an event object or an array of event objects")),
    }
}

async fn evaluate(logic: &Logic, id: &str, text: String) -> Handled {
    let index = parse(&text)?;
    let data = index.root(&text);
    let events = read_events(data, logic.options.max_events)?;
    let Some((compiled, version)) = logic.load(id).await? else {
        return Ok(no_template(id));
    };
    let now = Utc::now().naive_utc();
    let single = data.kind() != Kind::Array;
    let mut out = String::with_capacity(256);
    if !single {
        out.push('[');
    }
    for (i, event) in events.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        compiled.evaluate(event, now).map_err(|e| crashed(&e))?.write(&mut out);
    }
    if !single {
        out.push(']');
    }
    let mut reply = ok(out);
    set(&mut reply, VERSION_HEADER, &version.to_string());
    Ok(reply)
}

/// Several templates over the same events; a missing optional one is left out.
async fn evaluate_many(logic: &Logic, text: String) -> Handled {
    let index = parse(&text)?;
    let root = object(index.root(&text))?;
    let list = |name: &str| match member(root, name) {
        Some(v) if v.kind() == Kind::Array => Ok(v.elements().collect::<Vec<_>>()),
        Some(v) if v.kind() != Kind::Null => Err(Unreadable::Invalid),
        _ => Ok(Vec::new()),
    };
    let mut named = Vec::new();
    for template in list("templates")? {
        let entry = match template.kind() {
            Kind::Null => (None, false),
            _ => {
                let template = object(template)?;
                let optional = match member(template, "isOptional").map(Elem::kind) {
                    None | Some(Kind::False) => false,
                    Some(Kind::True) => true,
                    _ => return Err(Unreadable::Invalid.into()),
                };
                (string(member(template, "id"))?, optional)
            }
        };
        named.push(entry);
    }
    let events = list("events")?;

    let max = &logic.options;
    if named.is_empty() {
        return Ok(invalid("templates", "at least one template is required"));
    }
    if named.len() > max.max_templates {
        let message = format!("at most {} templates per request", max.max_templates);
        return Ok(invalid("templates", &message));
    }
    if named.iter().any(|(id, _)| id.as_deref().is_none_or(|id| id.trim().is_empty())) {
        return Ok(invalid("templates", "every template needs an id"));
    }
    if events.is_empty() {
        return Ok(invalid("events", "at least one event is required"));
    }
    if events.len() > max.max_events {
        return Ok(invalid("events", &format!("at most {} events per request", max.max_events)));
    }

    // An id named twice is evaluated once, and is required if either mention is.
    let mut ids: Vec<(String, bool)> = Vec::new();
    for (id, optional) in named {
        let id = id.unwrap_or_default();
        match ids.iter_mut().find(|(seen, _)| *seen == id) {
            Some(entry) => entry.1 &= optional,
            None => ids.push((id, optional)),
        }
    }
    let mut loaded = Vec::new();
    for (id, optional) in ids {
        match logic.load(&id).await? {
            Some((compiled, version)) => loaded.push((id, compiled, version)),
            None if optional => {}
            None => return Ok(no_template(&id)),
        }
    }

    let mut out = String::from("{\"versions\":{");
    for (i, (id, _, version)) in loaded.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_str(&mut out, id, Encoder::Strict);
        out.push_str(&format!(":{version}"));
    }
    out.push_str("},\"results\":[");
    let now = Utc::now().naive_utc();
    for (i, event) in events.into_iter().enumerate() {
        out.push_str(if i > 0 { ",{" } else { "{" });
        for (t, (id, compiled, _)) in loaded.iter().enumerate() {
            if t > 0 {
                out.push(',');
            }
            write_str(&mut out, id, Encoder::Strict);
            out.push(':');
            compiled.evaluate(event, now).map_err(|e| crashed(&e))?.write(&mut out);
        }
        out.push('}');
    }
    out.push_str("]}");
    Ok(ok(out))
}

async fn explain_one(logic: &Logic, id: &str, text: String) -> Handled {
    let index = parse(&text)?;
    let events = read_events(index.root(&text), logic.options.max_events)?;
    let [event] = events[..] else {
        return Ok(invalid("events", "explain takes exactly one event"));
    };
    let Some((compiled, version)) = logic.load(id).await? else {
        return Ok(no_template(id));
    };
    let now = Utc::now().naive_utc();
    Ok(ok(explain::explain(id, version, &compiled, event, now).map_err(|e| crashed(&e))?))
}

/// Case-insensitive query lookup; an empty value is an absent one.
fn query<'a>(query: Option<&'a str>, name: &str) -> Option<&'a str> {
    query?
        .split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, v)| k.eq_ignore_ascii_case(name) && !v.is_empty())
        .map(|(_, v)| v)
}

fn number(value: Option<&str>) -> Result<Option<i64>, Box<Reply>> {
    value.map(|v| v.parse().map_err(|_| Box::new(empty(StatusCode::BAD_REQUEST)))).transpose()
}

fn flag(value: Option<&str>) -> Result<bool, Box<Reply>> {
    match value {
        None => Ok(false),
        Some(v) if v.eq_ignore_ascii_case("true") => Ok(true),
        Some(v) if v.eq_ignore_ascii_case("false") => Ok(false),
        _ => Err(Box::new(empty(StatusCode::BAD_REQUEST))),
    }
}

/// `limit` and `before` of a history list.
fn page(q: Option<&str>) -> Result<(usize, Option<i64>), Box<Reply>> {
    let limit = number(query(q, "limit"))?;
    let before = number(query(q, "before"))?;
    if limit.is_some_and(|l| i32::try_from(l).is_err()) {
        return Err(Box::new(empty(StatusCode::BAD_REQUEST)));
    }
    if limit.is_some_and(|l| !(1..=MAX_LIMIT).contains(&l)) {
        return Err(Box::new(invalid("limit", &format!("limit must be between 1 and {MAX_LIMIT}"))));
    }
    Ok((limit.unwrap_or(DEFAULT_LIMIT) as usize, before))
}

#[derive(Debug, Clone, Copy)]
enum Route {
    List,
    EvaluateMany,
    Get,
    Put,
    Delete,
    Evaluate,
    Explain,
    GetRule,
    PutRule,
    DeleteRule,
    Versions,
    Version,
    Rollback,
    GetGroup,
    PutGroup,
    DeleteGroup,
    GroupVersions,
    GroupVersion,
    GroupRollback,
}

/// Method, then the segments after `v2/templates`; `*` is a parameter.
const ROUTES: &[(Method, &[&str], Route)] = &[
    (Method::GET, &[], Route::List),
    (Method::POST, &["evaluate"], Route::EvaluateMany),
    (Method::GET, &["*"], Route::Get),
    (Method::PUT, &["*"], Route::Put),
    (Method::DELETE, &["*"], Route::Delete),
    (Method::POST, &["*", "evaluate"], Route::Evaluate),
    (Method::POST, &["*", "explain"], Route::Explain),
    (Method::GET, &["*", "rules", "*"], Route::GetRule),
    (Method::PUT, &["*", "rules", "*"], Route::PutRule),
    (Method::DELETE, &["*", "rules", "*"], Route::DeleteRule),
    (Method::GET, &["*", "versions"], Route::Versions),
    (Method::GET, &["*", "versions", "*"], Route::Version),
    (Method::POST, &["*", "rollback", "*"], Route::Rollback),
    (Method::GET, &["*", "groups", "*"], Route::GetGroup),
    (Method::PUT, &["*", "groups", "*"], Route::PutGroup),
    (Method::DELETE, &["*", "groups", "*"], Route::DeleteGroup),
    (Method::GET, &["*", "groups", "*", "versions"], Route::GroupVersions),
    (Method::GET, &["*", "groups", "*", "versions", "*"], Route::GroupVersion),
    (Method::POST, &["*", "groups", "*", "rollback", "*"], Route::GroupRollback),
];

/// Percent-decodes one segment, leaving `%2F` as Kestrel does.
fn decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = |i: usize| bytes.get(i).and_then(|&b| (b as char).to_digit(16));
        if bytes[at] == b'%'
            && let (Some(high), Some(low)) = (hex(at + 1), hex(at + 2))
            && high * 16 + low != u32::from(b'/')
        {
            out.push((high * 16 + low) as u8);
            at += 3;
            continue;
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| segment.to_string())
}

fn route(method: &Method, segments: &[&str]) -> Result<(Route, Vec<String>), Reply> {
    let mut allowed: Vec<&str> = Vec::new();
    // A literal segment outranks a parameter, so the literal routes come first in the table.
    for (verb, pattern, route) in ROUTES {
        let matches = pattern.len() == segments.len()
            && pattern.iter().zip(segments).all(|(p, s)| *p == "*" && !s.is_empty() || p.eq_ignore_ascii_case(s));
        if !matches {
            continue;
        }
        if verb == method {
            let parameters = pattern.iter().zip(segments).filter(|(p, _)| **p == "*").map(|(_, s)| decode(s));
            return Ok((*route, parameters.collect()));
        }
        allowed.push(verb.as_str());
    }
    if allowed.is_empty() {
        return Err(empty(StatusCode::NOT_FOUND));
    }
    allowed.sort_unstable();
    allowed.dedup();
    let mut reply = empty(StatusCode::METHOD_NOT_ALLOWED);
    set(&mut reply, "allow", &allowed.join(", "));
    Err(reply)
}

async fn templates(logic: &Logic, request: Request<Incoming>, route: Route, parameters: Vec<String>) -> Handled {
    let parameter = |i: usize| parameters.get(i).map_or("", String::as_str);
    let id = parameter(0);
    let version_at = |i: usize| parameter(i).parse::<i64>().map_err(|_| Box::new(empty(StatusCode::BAD_REQUEST)));
    let q = request.uri().query().map(str::to_string);
    let q = q.as_deref();
    let headers = request.headers();
    let header = |name: &str| headers.get(name).map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let matching = if_match(header("if-match").as_deref());
    let matching = matching.as_deref();
    let changed_by = header(&logic.options.changed_by_header).filter(|v| !v.trim().is_empty());
    let changed_by = changed_by.as_deref();
    let include_expired = || flag(query(q, "includeExpired"));

    Ok(match route {
        Route::List => {
            let mut out = String::new();
            array(&mut out, logic.store.template_ids().await?, |out, id| write_str(out, &id, Encoder::Relaxed));
            ok(out)
        }
        Route::EvaluateMany => evaluate_many(logic, body(request).await?).await?,
        Route::Evaluate => evaluate(logic, id, body(request).await?).await?,
        Route::Explain => explain_one(logic, id, body(request).await?).await?,
        Route::Get => match logic.get(id, include_expired()?).await? {
            None => no_template(id),
            Some((template, version)) => {
                let mut reply = ok(template.json(Encoder::Relaxed));
                set(&mut reply, "etag", &document_etag(version));
                set(&mut reply, VERSION_HEADER, &version.to_string());
                reply
            }
        },
        Route::Put => {
            let text = body(request).await?;
            let template = Template::read(parse(&text)?.root(&text), Utc::now().naive_utc())?;
            respond(logic.put(id, template, matching, changed_by).await?, id, ack)
        }
        Route::Delete => respond(logic.delete(id, matching).await?, id, |_| None),
        Route::GetRule => {
            let name = parameter(1);
            match logic.rule(id, name, include_expired()?).await? {
                None => {
                    let detail = format!("no rule '{name}' in template '{id}'");
                    problem(StatusCode::NOT_FOUND, "No such rule", &detail)
                }
                Some(rule) => {
                    let mut out = String::new();
                    rule.write(&mut out, Encoder::Relaxed);
                    let mut reply = ok(out);
                    set(&mut reply, "etag", &quote(&rule_etag(&rule)));
                    reply
                }
            }
        }
        Route::PutRule => {
            let text = body(request).await?;
            let rule = Rule::read(parse(&text)?.root(&text))?;
            respond(logic.put_rule(id, parameter(1), rule, matching, changed_by).await?, id, ack)
        }
        Route::DeleteRule => respond(logic.delete_rule(id, parameter(1), matching, changed_by).await?, id, |_| None),
        Route::Versions => {
            let (limit, before) = page(q)?;
            ok(summaries(&logic.store.versions(id, limit, before).await?))
        }
        Route::Version => {
            let version = version_at(1)?;
            match logic.store.snapshot(id, version).await? {
                Some(template) => ok(template.json(Encoder::Relaxed)),
                None => no_version(id, version),
            }
        }
        Route::Rollback => {
            let version = version_at(1)?;
            match logic.rollback(id, version, changed_by).await? {
                outcome @ Outcome::Conflict(_) => respond(outcome, id, |_| None),
                Outcome::Ok { version, etag } => {
                    let (restored, _) = logic
                        .get(id, false)
                        .await?
                        .ok_or_else(|| crashed("a rollback did not leave a current template"))?;
                    let mut reply =
                        ok(format!("{{\"version\":{version},\"template\":{}}}", restored.json(Encoder::Relaxed)));
                    if let Some(etag) = etag {
                        set(&mut reply, "etag", &etag);
                    }
                    reply
                }
                _ => no_version(id, version),
            }
        }
        Route::GetGroup => {
            let group = parameter(1);
            match logic.group(id, group, include_expired()?).await? {
                None => {
                    let detail = format!("no group '{group}' in template '{id}'");
                    problem(StatusCode::NOT_FOUND, "No such group", &detail)
                }
                Some(view) => {
                    let mut reply = ok(group_rules(&view.rules));
                    set(&mut reply, "etag", &view.etag);
                    set(&mut reply, VERSION_HEADER, &view.version.to_string());
                    reply
                }
            }
        }
        Route::PutGroup => {
            let group = parameter(1).to_string();
            let text = body(request).await?;
            let index = parse(&text)?;
            let value = object(index.root(&text))?;
            let field = string(member(value, "aggregationField"))?;
            let list = match member(value, "rules") {
                Some(v) if v.kind() != Kind::Null => Some(Template::read_rules(v)?),
                _ => None,
            };
            respond(logic.put_group(id, &group, field, list, matching, changed_by).await?, id, ack)
        }
        Route::DeleteGroup => respond(logic.delete_group(id, parameter(1), matching, changed_by).await?, id, |_| None),
        Route::GroupVersions => {
            let (limit, before) = page(q)?;
            ok(summaries(&logic.store.group_versions(id, parameter(1), limit, before).await?))
        }
        Route::GroupVersion => {
            let group = parameter(1);
            let version = version_at(2)?;
            match logic.group_version(id, group, version).await? {
                Some(list) => ok(group_rules(&list)),
                None => {
                    let detail = format!(
                        "group '{group}' is not present at version {version} of template '{id}', or that version is not retained"
                    );
                    problem(StatusCode::NOT_FOUND, "No such version", &detail)
                }
            }
        }
        Route::GroupRollback => {
            let version = version_at(2)?;
            let (outcome, list) = logic.rollback_group(id, parameter(1), version, matching, changed_by).await?;
            respond(outcome, id, |version| {
                let mut out = format!("{{\"version\":{version},\"rules\":");
                rules(&mut out, &list, Encoder::Relaxed);
                out.push('}');
                Some(out)
            })
        }
    })
}

fn no_version(id: &str, version: i64) -> Reply {
    let detail = format!("no version {version} of template '{id}'");
    problem(StatusCode::NOT_FOUND, "No such version", &detail)
}

fn group_rules(list: &[Arc<Rule>]) -> String {
    let mut out = String::from("{\"rules\":");
    rules(&mut out, list, Encoder::Relaxed);
    out.push('}');
    out
}

async fn health(logic: &Logic) -> Reply {
    let up = tokio::time::timeout(std::time::Duration::from_secs(2), logic.store.ping()).await;
    let (status, text) = match up {
        Ok(Ok(())) => (StatusCode::OK, "Healthy"),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "Unhealthy"),
    };
    let mut reply = reply(status, "text/plain", text.to_string());
    set(&mut reply, "cache-control", "no-store, no-cache");
    set(&mut reply, "pragma", "no-cache");
    set(&mut reply, "expires", "Thu, 01 Jan 1970 00:00:00 GMT");
    reply
}

/// The document captured from the .NET service, with this request's server addresses.
fn openapi(request: &Request<Incoming>) -> Reply {
    let header = |name: &str| request.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
    let host = header("host");
    let forwarded = Some(header("x-forwarded-host")).filter(|h| !h.is_empty()).unwrap_or(host);
    let scheme = if forwarded.contains("localhost") { "http" } else { "https" };
    let mut servers = String::from("[{\"url\":");
    write_str(&mut servers, &format!("http://{host}/"), Encoder::Relaxed);
    servers.push_str("},{\"url\":");
    let prefix = header("x-forwarded-prefix");
    write_str(&mut servers, &format!("{scheme}://{forwarded}/{prefix}"), Encoder::Relaxed);
    servers.push_str("}]");
    ok(OPENAPI.replacen("\"__SERVERS__\"", &servers, 1))
}

/// Answers one request.
pub async fn handle(logic: Arc<Logic>, request: Request<Incoming>) -> Result<Reply, Infallible> {
    let path = request.uri().path().to_string();
    let trimmed = path.strip_prefix('/').unwrap_or(&path);
    let segments: Vec<&str> = trimmed.strip_suffix('/').unwrap_or(trimmed).split('/').collect();
    let span = crate::telemetry::Span::start(&request);
    // Kestrel refuses a request with a header that is not UTF-8.
    if request.headers().values().any(|v| std::str::from_utf8(v.as_bytes()).is_err()) {
        span.end("", StatusCode::BAD_REQUEST);
        return Ok(empty(StatusCode::BAD_REQUEST));
    }

    let (template, answer) = match segments[..] {
        [a] if a.eq_ignore_ascii_case("health") => ("/health".to_string(), health(&logic).await),
        [a, name] if a.eq_ignore_ascii_case("openapi") && request.method() == Method::GET => {
            let answer = match name.strip_suffix(".json") {
                Some("v1") => openapi(&request),
                Some(other) => reply(
                    StatusCode::NOT_FOUND,
                    "text/plain;charset=utf-8",
                    format!("No OpenAPI document with the name '{other}' was found."),
                ),
                None => empty(StatusCode::NOT_FOUND),
            };
            ("/openapi/{documentName}.json".to_string(), answer)
        }
        [a, b, ref rest @ ..] if a.eq_ignore_ascii_case("v2") && b.eq_ignore_ascii_case("templates") => {
            match route(request.method(), rest) {
                Ok((route, parameters)) => {
                    let template = crate::telemetry::route_template(
                        ROUTES
                            .iter()
                            .find_map(|(m, p, r)| (m == request.method() && *r as u8 == route as u8).then_some(*p)),
                    );
                    let answer = templates(&logic, request, route, parameters).await.unwrap_or_else(|e| *e);
                    (template, answer)
                }
                Err(answer) => (String::new(), answer),
            }
        }
        _ => (String::new(), empty(StatusCode::NOT_FOUND)),
    };
    span.end(&template, answer.status());
    Ok(answer)
}
