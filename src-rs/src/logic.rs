//! Everything the routes do: the compiled cache, the conditional commit loop, rules and groups.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{NaiveDateTime, TimeDelta, Utc};
use sha2::{Digest, Sha256};

use crate::config::Options;
use crate::engine::{self, Compiled};
use crate::json::Encoder;
use crate::model::{Rule, Stamp, Template, rules as write_rules};
use crate::store::{Error, Store, Stored};

const WRITE_ATTEMPTS: usize = 4;
const MAX_GROUP_NAME: usize = 256;
const COMPILED_TTL: Duration = Duration::from_secs(3600);

#[derive(Debug)]
pub enum Outcome {
    Ok { version: i64, etag: Option<String> },
    NotFound(Option<String>),
    PreconditionFailed,
    Invalid(Vec<(String, String)>),
    Conflict(Option<String>),
}

fn invalid(field: &str, reason: impl Into<String>) -> Outcome {
    Outcome::Invalid(vec![(field.to_string(), reason.into())])
}

pub fn quote(value: &str) -> String {
    format!("\"{value}\"")
}

pub fn document_etag(version: i64) -> String {
    quote(&version.to_string())
}

fn hash(json: &str) -> String {
    Sha256::digest(json.as_bytes())[..8].iter().map(|b| format!("{b:02X}")).collect()
}

/// The first 16 hex characters of a SHA-256 over the rule as stored.
pub fn rule_etag(rule: &Rule) -> String {
    let mut json = String::new();
    rule.write(&mut json, Encoder::Strict);
    hash(&json)
}

fn group_etag(rules: &[Arc<Rule>]) -> String {
    let mut json = String::new();
    write_rules(&mut json, rules, Encoder::Strict);
    hash(&json)
}

/// The header's value without quotes or weak marker.
pub fn if_match(header: Option<&str>) -> Option<String> {
    let value = header.filter(|h| !h.trim().is_empty())?.trim();
    if value == "*" {
        return Some("*".into());
    }
    Some(value.strip_prefix("W/").unwrap_or(value).trim().trim_matches('"').to_string())
}

fn valid_group(group: &str) -> bool {
    !group.is_empty() && group.encode_utf16().count() <= MAX_GROUP_NAME && !group.chars().any(char::is_control)
}

fn group_name_errors(rules: &[Arc<Rule>]) -> Vec<(String, String)> {
    rules
        .iter()
        .filter(|r| r.group.as_deref().is_some_and(|g| !g.is_empty() && !valid_group(g)))
        .map(|r| {
            let name = r.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| "(unnamed)".into());
            (name, format!("group must be at most {MAX_GROUP_NAME} characters with no control characters"))
        })
        .collect()
}

fn in_group(rule: &Rule, group: &str) -> bool {
    rule.group.as_deref() == Some(group)
}

fn rules_of(document: Option<&Template>, group: &str) -> Vec<Arc<Rule>> {
    document.map_or_else(Vec::new, |d| d.rules.iter().filter(|r| in_group(r, group)).cloned().collect())
}

/// The groups whose ordered rules differ between the two documents.
fn changed_groups(before: Option<&Template>, after: &Template) -> Vec<String> {
    let contents = |rules: &[Arc<Rule>]| {
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for rule in rules {
            if let Some(group) = rule.group.as_deref().filter(|g| valid_group(g)) {
                groups.entry(group.to_string()).or_default().push(rule_etag(rule));
            }
        }
        groups
    };
    let old = contents(before.map_or(&[], |b| &b.rules));
    let new = contents(&after.rules);
    let mut changed: Vec<String> =
        old.keys().chain(new.keys()).filter(|g| old.get(*g) != new.get(*g)).cloned().collect();
    changed.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    changed.dedup();
    changed
}

/// The group's rules, contiguous, where its first rule was; a new group is appended.
fn place(stored: &[Arc<Rule>], group: &str, replacement: &[Arc<Rule>]) -> Vec<Arc<Rule>> {
    let mut result = Vec::with_capacity(stored.len() + replacement.len());
    let mut placed = false;
    for rule in stored {
        if !in_group(rule, group) {
            result.push(rule.clone());
        } else if !placed {
            result.extend_from_slice(replacement);
            placed = true;
        }
    }
    if !placed {
        result.extend_from_slice(replacement);
    }
    result
}

/// What a read shows by default: ended rules hidden.
pub fn hide_ended(mut template: Template, now: NaiveDateTime) -> Template {
    template.rules.retain(|r| !r.is_expired(now));
    template
}

fn drop_ended(template: &mut Template, now: NaiveDateTime, retention_days: i64) {
    let keep = TimeDelta::try_days(retention_days).unwrap_or(TimeDelta::MAX);
    template
        .rules
        .retain(|r| r.expires_at.is_none_or(|end| end.at.checked_add_signed(keep).is_none_or(|gone| gone > now)));
}

/// What a writer decided after reading: commit a document, or stop and answer.
enum Decision {
    Write { next: Template, retry_on_race: bool, drop_ended: bool, etag: Etag },
    Stop(Outcome),
}

enum Etag {
    Document,
    Rule(String),
    Group(String),
    None,
}

fn write(next: Template, etag: Etag) -> Decision {
    Decision::Write { next, retry_on_race: true, drop_ended: true, etag }
}

pub struct GroupView {
    pub rules: Vec<Arc<Rule>>,
    pub etag: String,
    pub version: i64,
}

#[derive(Default)]
struct Cache {
    versions: HashMap<String, (i64, Instant)>,
    compiled: HashMap<String, (i64, Arc<Compiled>, Instant)>,
}

pub struct Logic {
    pub options: Options,
    pub store: Store,
    cache: Mutex<Cache>,
}

fn now() -> NaiveDateTime {
    Utc::now().naive_utc()
}

fn changed_by_or_unknown(changed_by: Option<&str>) -> Option<String> {
    Some(changed_by.filter(|c| !c.is_empty()).unwrap_or("Unknown").to_string())
}

fn unique_name<'a>(rules: &'a [Arc<Rule>], name: &str) -> Option<&'a Arc<Rule>> {
    rules.iter().find(|r| r.name.as_deref() == Some(name))
}

impl Logic {
    pub fn new(options: Options, store: Store) -> Logic {
        Logic { options, store, cache: Mutex::default() }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The compiled document and its version. A pod trusts its version check for `TemplateVersionCache:Duration`.
    pub async fn load(&self, id: &str) -> Result<Option<(Arc<Compiled>, i64)>, Error> {
        let checked = self.cache().versions.get(id).filter(|v| v.1.elapsed() < self.options.version_cache).map(|v| v.0);
        let version = match checked {
            Some(version) => version,
            None => {
                let version = self.store.version(id).await?;
                // Ids never written are not remembered, or any caller could grow the cache.
                if version > 0 {
                    self.cache().versions.insert(id.to_string(), (version, Instant::now()));
                }
                version
            }
        };
        if let Some((cached, compiled, at)) = self.cache().compiled.get(id)
            && *cached == version
            && at.elapsed() < COMPILED_TTL
        {
            return Ok(Some((compiled.clone(), version)));
        }
        let Some(document) = self.store.document(id).await? else {
            return Ok(None);
        };
        let compiled = Arc::new(engine::compile(&document).map_err(Error)?);
        let mut cache = self.cache();
        cache.compiled.retain(|_, entry| entry.2.elapsed() < COMPILED_TTL);
        cache.compiled.insert(id.to_string(), (version, compiled.clone(), Instant::now()));
        Ok(Some((compiled, version)))
    }

    fn invalidate(&self, id: &str) {
        let mut cache = self.cache();
        cache.versions.remove(id);
        cache.compiled.remove(id);
    }

    pub async fn get(&self, id: &str, include_expired: bool) -> Result<Option<(Template, i64)>, Error> {
        let stored = self.store.read(id).await?;
        Ok(stored.document.map(|d| (if include_expired { d } else { hide_ended(d, now()) }, stored.version)))
    }

    /// Read, decide, commit on condition of the version read; a lost race re-reads and decides again.
    async fn commit(&self, id: &str, decide: impl Fn(&Stored) -> Decision) -> Result<Outcome, Error> {
        for _ in 0..WRITE_ATTEMPTS {
            let stored = self.store.read(id).await?;
            let (mut next, retry_on_race, dropping, etag) = match decide(&stored) {
                Decision::Stop(outcome) => return Ok(outcome),
                Decision::Write { next, retry_on_race, drop_ended, etag } => (next, retry_on_race, drop_ended, etag),
            };
            let history = self.options.history(id);
            let at = now();
            if dropping {
                drop_ended(&mut next, at, history.expired_rule_retention_days);
            }
            let changed = changed_groups(stored.document.as_ref(), &next);
            next.updated_at = Stamp::utc(at);
            let Some(version) = self.store.commit(id, &next, stored.version, &changed, history).await? else {
                if !retry_on_race {
                    return Ok(Outcome::PreconditionFailed);
                }
                continue;
            };
            self.invalidate(id);
            let etag = match etag {
                Etag::Document => Some(document_etag(version)),
                Etag::Rule(name) => unique_name(&next.rules, &name).map(|r| quote(&rule_etag(r))),
                Etag::Group(group) => Some(quote(&group_etag(&rules_of(Some(&next), &group)))),
                Etag::None => None,
            };
            return Ok(Outcome::Ok { version, etag });
        }
        Ok(Outcome::Conflict(None))
    }

    /// A whole-document PUT stores its body as sent, ended rules included.
    pub async fn put(
        &self,
        id: &str,
        mut template: Template,
        if_match: Option<&str>,
        changed_by: Option<&str>,
    ) -> Result<Outcome, Error> {
        let mut errors = engine::validate(&template.rules);
        errors.extend(group_name_errors(&template.rules));
        if !errors.is_empty() {
            return Ok(Outcome::Invalid(errors));
        }
        template.changed_by = changed_by_or_unknown(changed_by);
        let expected = match if_match {
            None | Some("*") => None,
            Some(value) => match value.trim().parse::<i64>() {
                Ok(version) => Some(version),
                Err(_) => return Ok(Outcome::PreconditionFailed),
            },
        };
        self.commit(id, |stored| {
            let missing = if_match == Some("*") && stored.document.is_none();
            if missing || expected.is_some_and(|v| v != stored.version) {
                return Decision::Stop(Outcome::PreconditionFailed);
            }
            Decision::Write {
                next: template.clone(),
                retry_on_race: expected.is_none(),
                drop_ended: false,
                etag: Etag::Document,
            }
        })
        .await
    }

    pub async fn delete(&self, id: &str, if_match: Option<&str>) -> Result<Outcome, Error> {
        let stored = self.store.read(id).await?;
        if stored.document.is_none() {
            return Ok(Outcome::NotFound(Some(format!("no template '{id}'"))));
        }
        if if_match.is_some_and(|m| m != "*" && m.trim().parse::<i64>().ok() != Some(stored.version)) {
            return Ok(Outcome::PreconditionFailed);
        }
        let deleted = self.store.delete(id).await?;
        self.invalidate(id);
        Ok(if deleted { Outcome::Ok { version: 0, etag: None } } else { Outcome::NotFound(None) })
    }

    /// A rollback is a new version; history is never rewritten.
    pub async fn rollback(&self, id: &str, version: i64, changed_by: Option<&str>) -> Result<Outcome, Error> {
        let Some(mut old) = self.store.snapshot(id, version).await? else {
            return Ok(Outcome::NotFound(None));
        };
        old.changed_by = changed_by_or_unknown(changed_by);
        self.commit(id, |_| write(old.clone(), Etag::Document)).await
    }

    pub async fn rule(&self, id: &str, name: &str, include_expired: bool) -> Result<Option<Arc<Rule>>, Error> {
        let stored = self.store.read(id).await?;
        let rule = stored.document.as_ref().and_then(|d| unique_name(&d.rules, name)).cloned();
        Ok(rule.filter(|r| include_expired || !r.is_expired(now())))
    }

    async fn mutate_rules(
        &self,
        id: &str,
        name: &str,
        if_match: Option<&str>,
        changed_by: Option<&str>,
        mutate: impl Fn(&mut Vec<Arc<Rule>>) -> Option<Outcome>,
    ) -> Result<Outcome, Error> {
        self.commit(id, |stored| {
            let Some(document) = &stored.document else {
                return Decision::Stop(Outcome::NotFound(Some(format!("no template '{id}'"))));
            };
            let existing = unique_name(&document.rules, name);
            let holds = match if_match {
                None => true,
                Some("*") => existing.is_some(),
                Some(etag) => existing.is_some_and(|r| rule_etag(r) == etag),
            };
            if !holds {
                return Decision::Stop(Outcome::PreconditionFailed);
            }
            let mut next = document.clone();
            if let Some(failure) = mutate(&mut next.rules) {
                return Decision::Stop(failure);
            }
            next.changed_by = changed_by_or_unknown(changed_by);
            write(next, Etag::Rule(name.to_string()))
        })
        .await
    }

    pub async fn put_rule(
        &self,
        id: &str,
        name: &str,
        mut rule: Rule,
        if_match: Option<&str>,
        changed_by: Option<&str>,
    ) -> Result<Outcome, Error> {
        match rule.name.as_deref() {
            Some(body) if !body.is_empty() && body != name => {
                let reason = format!("body names the rule '{body}'; it must match the route or be omitted");
                return Ok(invalid(name, reason));
            }
            Some(body) if !body.is_empty() => {}
            _ => rule.name = Some(name.to_string()),
        }
        let rule = Arc::new(rule);
        let one = std::slice::from_ref(&rule);
        let mut errors = engine::validate(one);
        errors.extend(group_name_errors(one));
        self.mutate_rules(id, name, if_match, changed_by, |rules| {
            if !errors.is_empty() {
                return Some(Outcome::Invalid(errors.clone()));
            }
            match rules.iter().position(|r| r.name.as_deref() == Some(name)) {
                Some(at) => rules[at] = rule.clone(),
                None => rules.push(rule.clone()),
            }
            None
        })
        .await
    }

    pub async fn delete_rule(
        &self,
        id: &str,
        name: &str,
        if_match: Option<&str>,
        changed_by: Option<&str>,
    ) -> Result<Outcome, Error> {
        self.mutate_rules(id, name, if_match, changed_by, |rules| {
            match rules.iter().position(|r| r.name.as_deref() == Some(name)) {
                Some(at) => {
                    rules.remove(at);
                    None
                }
                None => Some(Outcome::NotFound(Some(format!("no rule '{name}'")))),
            }
        })
        .await
    }

    /// `None` only when the group has no stored rules; the ETag covers ended ones.
    pub async fn group(&self, id: &str, group: &str, include_expired: bool) -> Result<Option<GroupView>, Error> {
        let stored = self.store.read(id).await?;
        let mut rules = rules_of(stored.document.as_ref(), group);
        if rules.is_empty() {
            return Ok(None);
        }
        let etag = quote(&group_etag(&rules));
        if !include_expired {
            let at = now();
            rules.retain(|r| !r.is_expired(at));
        }
        Ok(Some(GroupView { rules, etag, version: stored.version }))
    }

    pub async fn group_version(&self, id: &str, group: &str, version: i64) -> Result<Option<Vec<Arc<Rule>>>, Error> {
        let document = self.store.snapshot(id, version).await?;
        Ok(Some(rules_of(document.as_ref(), group)).filter(|r| !r.is_empty()))
    }

    pub async fn put_group(
        &self,
        id: &str,
        group: &str,
        aggregation_field: Option<String>,
        rules: Option<Vec<Arc<Rule>>>,
        if_match: Option<&str>,
        changed_by: Option<&str>,
    ) -> Result<Outcome, Error> {
        if !valid_group(group) {
            let reason = format!("a group name is 1 to {MAX_GROUP_NAME} characters with no control characters");
            return Ok(invalid("(group)", reason));
        }
        let Some(rules) = rules else {
            return Ok(invalid("(document)", "no body; expected {\"rules\": [...]}"));
        };
        if rules.is_empty() {
            return Ok(invalid("rules", "no rules; use DELETE to remove a group"));
        }
        let mut errors = Vec::new();
        let mut names = HashSet::new();
        for rule in &rules {
            match rule.name.as_deref().filter(|n| !n.is_empty()) {
                None => errors.push(("(unnamed)".to_string(), "every rule in a group write needs a name".to_string())),
                Some(name) if !names.insert(name) => {
                    errors.push((name.to_string(), "the name appears more than once in the body".to_string()));
                }
                Some(name) => {
                    if let Some(other) = rule.group.as_deref().filter(|g| *g != group) {
                        let reason =
                            format!("body puts the rule in group '{other}'; it must match the route or be omitted");
                        errors.push((name.to_string(), reason));
                    }
                }
            }
        }
        if errors.is_empty() {
            errors = engine::validate(&rules);
        }
        if !errors.is_empty() {
            return Ok(Outcome::Invalid(errors));
        }
        let rules = rules
            .into_iter()
            .map(|r| {
                let mut rule = (*r).clone();
                rule.group = Some(group.to_string());
                Arc::new(rule)
            })
            .collect::<Vec<_>>();
        let required = aggregation_field.clone();
        self.write_group(id, group, rules, aggregation_field, required, if_match, changed_by, false).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_group(
        &self,
        id: &str,
        group: &str,
        rules: Vec<Arc<Rule>>,
        create_with: Option<String>,
        required: Option<String>,
        if_match: Option<&str>,
        changed_by: Option<&str>,
        rollback: bool,
    ) -> Result<Outcome, Error> {
        let etag = group_etag(&rules);
        self.commit(id, |stored| {
            let empty = Vec::new();
            let stored_rules = stored.document.as_ref().map_or(&empty, |d| &d.rules);
            let stored_group = rules_of(stored.document.as_ref(), group);
            if !group_precondition(&stored_group, if_match) {
                return Decision::Stop(Outcome::PreconditionFailed);
            }
            match &stored.document {
                None if create_with.as_deref().is_none_or(str::is_empty) => {
                    let reason = format!("template '{id}' does not exist; aggregationField is required to create it");
                    return Decision::Stop(invalid("aggregationField", reason));
                }
                Some(document) if required.is_some() && required != document.aggregation_field => {
                    let actual = document.aggregation_field.as_deref().unwrap_or("");
                    let reason = format!("the template's aggregationField is '{actual}'");
                    return Decision::Stop(invalid("aggregationField", reason));
                }
                _ => {}
            }
            // Rule names stay unique across the document.
            for rule in &rules {
                let Some(owner) = stored_rules.iter().find(|r| r.name == rule.name && !in_group(r, group)) else {
                    continue;
                };
                let name = rule.name.as_deref().unwrap_or("");
                let owned = match owner.group.as_deref().filter(|g| !g.is_empty()) {
                    Some(g) => format!("group '{g}'"),
                    None => "an ungrouped rule".to_string(),
                };
                return Decision::Stop(if rollback {
                    Outcome::Conflict(Some(format!("rule '{name}' of group '{group}' is now owned by {owned}")))
                } else {
                    invalid(name, format!("the name is already used by {owned}"))
                });
            }
            // A write asking for exactly what the group holds commits nothing, so a retry is idempotent.
            if !stored_group.is_empty() && group_etag(&stored_group) == etag {
                return Decision::Stop(Outcome::Ok { version: stored.version, etag: Some(quote(&etag)) });
            }
            let mut next = stored.document.clone().unwrap_or_else(|| Template {
                rules: Vec::new(),
                aggregation_field: create_with.clone(),
                changed_by: None,
                updated_at: Stamp::utc(now()),
            });
            next.rules = place(stored_rules, group, &rules);
            next.changed_by = changed_by_or_unknown(changed_by);
            write(next, Etag::Group(group.to_string()))
        })
        .await
    }

    pub async fn delete_group(
        &self,
        id: &str,
        group: &str,
        if_match: Option<&str>,
        changed_by: Option<&str>,
    ) -> Result<Outcome, Error> {
        self.commit(id, |stored| {
            let stored_group = rules_of(stored.document.as_ref(), group);
            let Some(document) = stored.document.as_ref().filter(|_| !stored_group.is_empty()) else {
                return Decision::Stop(Outcome::NotFound(Some(format!("no group '{group}' in template '{id}'"))));
            };
            if !group_precondition(&stored_group, if_match) {
                return Decision::Stop(Outcome::PreconditionFailed);
            }
            let mut next = document.clone();
            next.rules.retain(|r| !in_group(r, group));
            next.changed_by = changed_by_or_unknown(changed_by);
            write(next, Etag::None)
        })
        .await
    }

    /// Restores the group as it stood at `version`, as a new version, leaving the other rules alone.
    pub async fn rollback_group(
        &self,
        id: &str,
        group: &str,
        version: i64,
        if_match: Option<&str>,
        changed_by: Option<&str>,
    ) -> Result<(Outcome, Vec<Arc<Rule>>), Error> {
        let Some(snapshot) = self.store.snapshot(id, version).await? else {
            let detail = format!("no version {version} of template '{id}'");
            return Ok((Outcome::NotFound(Some(detail)), Vec::new()));
        };
        let rules = rules_of(Some(&snapshot), group);
        if rules.is_empty() {
            let detail = format!("group '{group}' is not present at version {version}; use DELETE to remove it");
            return Ok((Outcome::NotFound(Some(detail)), Vec::new()));
        }
        let create_with = snapshot.aggregation_field;
        let outcome = self.write_group(id, group, rules.clone(), create_with, None, if_match, changed_by, true).await?;
        Ok((outcome, rules))
    }
}

fn group_precondition(stored: &[Arc<Rule>], if_match: Option<&str>) -> bool {
    match if_match {
        None => true,
        Some("*") => !stored.is_empty(),
        Some(etag) => !stored.is_empty() && group_etag(stored) == etag,
    }
}
