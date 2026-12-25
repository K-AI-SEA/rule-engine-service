//! Settings with .NET's sources: `appsettings.json`, then `Section__Key` environment variables, then `_FILE`
//! variables naming a mounted secret. Keys ignore case.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::json::{Doc, Elem, Kind};

#[derive(Debug, Default)]
pub struct Settings(BTreeMap<String, String>);

impl Settings {
    pub fn set(&mut self, key: &str, value: impl Into<String>) {
        self.0.insert(key.replace("__", ":").to_ascii_lowercase(), value.into());
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(&key.to_ascii_lowercase()).map(String::as_str)
    }

    fn merge(&mut self, prefix: &str, value: Elem<'_>) {
        let child = |name: &str| if prefix.is_empty() { name.to_string() } else { format!("{prefix}:{name}") };
        match value.kind() {
            Kind::Object => {
                for (key, value) in value.members() {
                    self.merge(&child(&key.str().unwrap_or_default()), value);
                }
            }
            Kind::Array => {
                for (i, value) in value.elements().enumerate() {
                    self.merge(&child(&i.to_string()), value);
                }
            }
            Kind::Null => {}
            _ => self.set(prefix, value.str().map_or_else(|| value.raw().to_string(), |s| s.into_owned())),
        }
    }

    pub fn load() -> Result<Settings, String> {
        let mut settings = Settings::default();
        if let Ok(text) = std::fs::read_to_string("appsettings.json") {
            let doc = Doc::parse(text.trim_start_matches('\u{feff}')).ok_or("appsettings.json is not plain JSON")?;
            settings.merge("", doc.root());
        }
        let vars: Vec<_> =
            std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
        for (name, value) in &vars {
            settings.set(name, value.clone());
        }
        for (name, path) in &vars {
            if let Some(key) = name.strip_suffix("_FILE") {
                let secret = std::fs::read_to_string(path)
                    .map_err(|e| format!("{name} points at a file that cannot be read ({path}): {e}"))?;
                settings.set(key, secret.trim());
            }
        }
        Ok(settings)
    }

    fn number(&self, key: &str) -> Result<Option<i64>, String> {
        self.get(key)
            .filter(|v| !v.is_empty())
            .map(|v| v.trim().parse::<i32>().map(i64::from).map_err(|_| format!("{key} is not a whole number: {v}")))
            .transpose()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct History {
    pub retention_days: i64,
    pub min_versions: i64,
    pub expired_rule_retention_days: i64,
}

#[derive(Debug)]
pub struct Options {
    pub redis: String,
    /// `{ENVIRONMENT}:{KeyPrefix}:`, in front of every key.
    pub prefix: String,
    pub tenant_key_format: String,
    pub changed_by_header: String,
    pub max_events: usize,
    pub max_templates: usize,
    pub version_cache: Duration,
    history: History,
    history_rules: Vec<(String, History)>,
}

impl Options {
    /// Fails on a bad value, so the service stops at start instead of silently keeping or dropping history.
    pub fn read(s: &Settings) -> Result<Options, String> {
        let mut errors = Vec::new();
        let key_prefix = s.get("Templates:KeyPrefix").unwrap_or("");
        if !key_prefix.chars().all(|c| c.is_ascii_alphanumeric() || ":_.-".contains(c)) {
            errors.push("Templates:KeyPrefix may contain only letters, digits and : _ . -".to_string());
        }
        let tenant_key_format = s.get("Templates:TenantKeyFormat").unwrap_or("{tenant}-templates");
        if !tenant_key_format.contains("{tenant}") {
            errors.push("Templates:TenantKeyFormat must contain {tenant}".into());
        }
        let changed_by_header = s.get("Templates:ChangedByHeader").unwrap_or("userid");
        if changed_by_header.trim().is_empty() {
            errors.push("Templates:ChangedByHeader must not be empty".into());
        }

        let mut history_value = |key: String, fallback: i64| -> Result<i64, String> {
            let value = s.number(&key)?.unwrap_or(fallback);
            if value < 0 {
                errors.push(format!("{key} must be 0 or more (was {value})"));
            }
            Ok(value)
        };
        let history = History {
            retention_days: history_value("TemplateHistory:RetentionDays".into(), 90)?,
            min_versions: history_value("TemplateHistory:MinVersions".into(), 0)?,
            expired_rule_retention_days: history_value("TemplateHistory:ExpiredRuleRetentionDays".into(), 0)?,
        };
        let mut history_rules = Vec::new();
        let mut missing = Vec::new();
        for i in 0.. {
            let key = |name: &str| format!("TemplateHistory:Rules:{i}:{name}");
            let names = ["Pattern", "RetentionDays", "MinVersions", "ExpiredRuleRetentionDays"];
            if names.iter().all(|n| s.get(&key(n)).is_none()) {
                break;
            }
            let pattern = s.get(&key("Pattern")).unwrap_or("").to_string();
            if pattern.is_empty() {
                missing.push(format!("{} must not be empty", key("Pattern")));
            }
            let rule = History {
                retention_days: history_value(key("RetentionDays"), history.retention_days)?,
                min_versions: history_value(key("MinVersions"), history.min_versions)?,
                expired_rule_retention_days: history_value(
                    key("ExpiredRuleRetentionDays"),
                    history.expired_rule_retention_days,
                )?,
            };
            history_rules.push((pattern, rule));
        }
        errors.extend(missing);

        let redis = s.get("ConnectionStrings:Redis").ok_or("No redis connection string found")?.to_string();
        let segment = if key_prefix.is_empty() { "templates" } else { key_prefix };
        let options = Options {
            redis,
            prefix: format!("{}:{segment}:", s.get("ENVIRONMENT").unwrap_or("local")),
            tenant_key_format: tenant_key_format.into(),
            changed_by_header: changed_by_header.into(),
            max_events: s.number("TemplateApi:MaxEventsPerRequest")?.unwrap_or(100).max(0) as usize,
            max_templates: s.number("TemplateApi:MaxTemplateIdsPerRequest")?.unwrap_or(10).max(0) as usize,
            version_cache: Duration::from_millis(
                s.number("TemplateVersionCache:Duration")?.unwrap_or(5000).max(1) as u64
            ),
            history,
            history_rules,
        };
        if errors.is_empty() { Ok(options) } else { Err(errors.join("; ")) }
    }

    /// The settings of the first rule whose pattern matches the id, else the top-level ones.
    pub fn history(&self, template_id: &str) -> History {
        self.history_rules.iter().find(|(p, _)| glob(p, template_id)).map_or(self.history, |(_, h)| *h)
    }
}

/// `*` is the only wildcard.
fn glob(pattern: &str, value: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(mut rest) = value.strip_prefix(parts.next().unwrap_or("")) else {
        return false;
    };
    let mut parts: Vec<_> = parts.collect();
    let Some(last) = parts.pop() else {
        return rest.is_empty();
    };
    for part in parts {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matches_like_the_dotnet_one() {
        assert!(glob("promotion-*", "promotion-1"));
        assert!(glob("*a*b", "xxaxxb"));
        assert!(glob("a", "a"));
        assert!(!glob("a*a", "a"));
        assert!(!glob("Promotion-*", "promotion-1"));
    }

    #[test]
    fn bad_values_fail() {
        let mut settings = Settings::default();
        settings.set("ConnectionStrings__Redis", "redis:6379");
        settings.set("TemplateHistory__Rules__0__RetentionDays", "-1");
        let error = Options::read(&settings).unwrap_err();
        assert!(error.contains("Rules:0:RetentionDays must be 0 or more"), "{error}");
        assert!(error.contains("Rules:0:Pattern must not be empty"), "{error}");
    }
}
