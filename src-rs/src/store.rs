//! Redis storage, key for key and byte for byte what the .NET repository writes, so both can serve one Redis.

use chrono::{NaiveDateTime, Utc};
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use redis::{AsyncCommands, Client, ConnectionAddr, ConnectionInfo, IntoConnectionInfo, RedisConnectionInfo, Script};

use crate::config::Options;
use crate::json::{Doc, Encoder, write_str};
use crate::model::{Stamp, Template, array, member, string};

const INDEX_KEY: &str = "templates:index";
const DELETE_ATTEMPTS: usize = 8;

#[derive(Debug)]
pub struct Error(pub String);

impl From<redis::RedisError> for Error {
    fn from(error: redis::RedisError) -> Self {
        Error(format!("redis: {error}"))
    }
}

/// The current document and the version counter, read together. The counter survives a delete.
pub struct Stored {
    pub document: Option<Template>,
    pub version: i64,
}

pub struct Summary {
    pub version: i64,
    pub updated_at: Stamp,
    pub changed_by: Option<String>,
    pub groups: Option<Vec<String>>,
}

struct Meta {
    updated_at: Stamp,
    changed_by: Option<String>,
    groups: Vec<String>,
}

fn read_meta(bytes: &str) -> Option<Meta> {
    let doc = Doc::parse(bytes)?;
    let root = doc.root();
    Some(Meta {
        updated_at: Stamp::parse(&member(root, "updatedAt")?.str()?)?,
        changed_by: string(member(root, "changedBy")).ok()?,
        groups: member(root, "groups").map(|g| g.elements().filter_map(|e| Some(e.str()?.into_owned())).collect())?,
    })
}

fn parse_template(text: String) -> Result<Template, Error> {
    let doc = Doc::parse(text).ok_or_else(|| Error("a stored document is not JSON".into()))?;
    Template::read(doc.root(), Utc::now().naive_utc()).map_err(|_| Error("a stored document cannot be read".into()))
}

/// `abortConnect=false`: start without Redis and connect when it appears.
pub fn abort_on_connect_failure(configured: &str) -> bool {
    !configured.split(',').filter_map(|p| p.split_once('=')).any(|(key, value)| {
        key.trim().eq_ignore_ascii_case("abortConnect") && value.trim().eq_ignore_ascii_case("false")
    })
}

/// The connection string of StackExchange.Redis: `host:port,password=…,ssl=true,…`.
pub fn connection_info(configured: &str) -> Result<ConnectionInfo, Error> {
    let (mut host, mut port, mut tls) = (None, None, false);
    let mut settings = RedisConnectionInfo::default();
    for part in configured.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once('=') {
            None if host.is_none() => {
                let (name, number) = match part.rsplit_once(':') {
                    Some((name, number)) => (name, Some(number)),
                    None => (part, None),
                };
                host = Some(name.trim_matches(['[', ']']).to_string());
                port =
                    number.map(|n| n.parse::<u16>().map_err(|_| Error(format!("bad Redis port: {n}")))).transpose()?;
            }
            None => {}
            Some((key, value)) => match key.trim().to_ascii_lowercase().as_str() {
                "password" => settings = settings.set_password(value),
                "user" | "username" | "name" if !key.eq_ignore_ascii_case("name") => {
                    settings = settings.set_username(value);
                }
                "defaultdatabase" => {
                    settings = settings.set_db(value.parse().map_err(|_| Error(format!("bad database: {value}")))?);
                }
                "ssl" => tls = value.eq_ignore_ascii_case("true"),
                _ => {}
            },
        }
    }
    let host = host.ok_or_else(|| Error("the Redis connection string names no host".into()))?;
    let port = port.unwrap_or(if tls { 6380 } else { 6379 });
    let address = if tls {
        ConnectionAddr::TcpTls { host, port, insecure: false, tls_params: None }
    } else {
        ConnectionAddr::Tcp(host, port)
    };
    Ok(address.into_connection_info()?.set_redis_settings(settings))
}

// One atomic step, conditional on the version that was read: the document, the counter, the snapshot and every
// index entry, so no committed version is ever without its history.
const COMMIT: &str = r#"
local current = redis.call('GET', KEYS[2])
if ARGV[1] == '0' then
  if current then return 0 end
elseif current ~= ARGV[1] then
  return 0
end
redis.call('SET', KEYS[1], ARGV[2])
redis.call('INCR', KEYS[2])
redis.call('SADD', KEYS[3], ARGV[3])
redis.call('SET', KEYS[4], ARGV[2])
redis.call('ZADD', KEYS[5], ARGV[4], ARGV[5])
redis.call('HSET', KEYS[6], ARGV[5], ARGV[6])
for i = 7, #ARGV do redis.call('ZADD', KEYS[7], 0, ARGV[i]) end
return 1
"#;

pub struct Store {
    connection: ConnectionManager,
    commit: Script,
    prefix: String,
    tenant_key_format: String,
}

struct Keys {
    document: String,
    version: String,
    versions: String,
    meta: String,
    groups: String,
}

/// `<group>\0<version, 19 digits>`: one lexical range per group, in version order.
fn group_member(group: &str, version: i64) -> String {
    format!("{group}\0{version:019}")
}

/// The versions to prune from (version, write time) pairs: written before the cutoff, except the newest such one
/// (in force when the window opened) and the `min_versions` newest.
pub fn select_pruned(mut versions: Vec<(i64, f64)>, cutoff: f64, min_versions: i64) -> Vec<i64> {
    versions.sort_by_key(|v| std::cmp::Reverse(v.0));
    let in_force = versions.iter().find(|v| v.1 < cutoff).map(|v| v.0);
    versions
        .into_iter()
        .skip(min_versions.max(0) as usize)
        .filter(|&(version, written)| written < cutoff && Some(version) != in_force)
        .map(|v| v.0)
        .collect()
}

impl Store {
    pub fn new(options: &Options) -> Result<Store, Error> {
        let client = Client::open(connection_info(&options.redis)?)?;
        let config = ConnectionManagerConfig::new();
        Ok(Store {
            connection: ConnectionManager::new_lazy_with_config(client, config)?,
            commit: Script::new(COMMIT),
            prefix: options.prefix.clone(),
            tenant_key_format: options.tenant_key_format.clone(),
        })
    }

    fn keys(&self, id: &str) -> Keys {
        let document = format!("{}{}", self.prefix, self.tenant_key_format.replace("{tenant}", id));
        Keys {
            version: format!("{document}:version"),
            versions: format!("{document}:versions"),
            meta: format!("{document}:vmeta"),
            groups: format!("{document}:gidx"),
            document,
        }
    }

    fn snapshot_key(&self, keys: &Keys, version: i64) -> String {
        format!("{}:v{version}", keys.document)
    }

    fn index_key(&self) -> String {
        format!("{}{INDEX_KEY}", self.prefix)
    }

    pub async fn ping(&self) -> Result<(), Error> {
        let mut db = self.connection.clone();
        redis::cmd("PING").query_async::<()>(&mut db).await?;
        Ok(())
    }

    pub async fn read(&self, id: &str) -> Result<Stored, Error> {
        let mut db = self.connection.clone();
        let keys = self.keys(id);
        let (document, version): (Option<String>, Option<i64>) =
            redis::pipe().atomic().get(&keys.document).get(&keys.version).query_async(&mut db).await?;
        Ok(Stored { document: document.map(parse_template).transpose()?, version: version.unwrap_or(0) })
    }

    pub async fn document(&self, id: &str) -> Result<Option<Template>, Error> {
        let mut db = self.connection.clone();
        let text: Option<String> = db.get(self.keys(id).document).await?;
        text.map(parse_template).transpose()
    }

    pub async fn version(&self, id: &str) -> Result<i64, Error> {
        let mut db = self.connection.clone();
        let version: Option<i64> = db.get(self.keys(id).version).await?;
        Ok(version.unwrap_or(0))
    }

    pub async fn snapshot(&self, id: &str, version: i64) -> Result<Option<Template>, Error> {
        let mut db = self.connection.clone();
        let text: Option<String> = db.get(self.snapshot_key(&self.keys(id), version)).await?;
        text.map(parse_template).transpose()
    }

    /// The new version, or `None` when the counter moved since `observed` was read.
    pub async fn commit(
        &self,
        id: &str,
        document: &Template,
        observed: i64,
        changed_groups: &[String],
        history: crate::config::History,
    ) -> Result<Option<i64>, Error> {
        let version = observed + 1;
        let json = document.json(Encoder::Strict);
        let now = document.updated_at;
        let mut meta = String::from("{\"updatedAt\":");
        write_str(&mut meta, &now.json(), Encoder::Relaxed);
        meta.push_str(",\"changedBy\":");
        crate::model::optional(&mut meta, document.changed_by.as_deref(), Encoder::Strict);
        meta.push_str(",\"groups\":");
        array(&mut meta, changed_groups, |out, group| write_str(out, group, Encoder::Strict));
        meta.push('}');

        let keys = self.keys(id);
        let mut script = self.commit.prepare_invoke();
        script
            .key(&keys.document)
            .key(&keys.version)
            .key(self.index_key())
            .key(self.snapshot_key(&keys, version))
            .key(&keys.versions)
            .key(&keys.meta)
            .key(&keys.groups)
            .arg(observed.max(0))
            .arg(json)
            .arg(id)
            .arg(now.at.and_utc().timestamp())
            .arg(version)
            .arg(meta);
        for group in changed_groups {
            script.arg(group_member(group, version));
        }
        let mut db = self.connection.clone();
        let committed: i32 = script.invoke_async(&mut db).await?;
        if committed == 0 {
            return Ok(None);
        }

        // Pruning only removes history, so a failure leaves more of it and the next write retries.
        if let Err(error) = self.prune(&keys, now.at, history).await {
            eprintln!("warn: pruning the history of {id} failed; it is retried on the next write: {}", error.0);
        }
        Ok(Some(version))
    }

    async fn prune(&self, keys: &Keys, now: NaiveDateTime, history: crate::config::History) -> Result<(), Error> {
        if history.retention_days == 0 {
            return Ok(());
        }
        let mut db = self.connection.clone();
        let entries: Vec<(i64, f64)> = db.zrange_withscores(&keys.versions, 0, -1).await?;
        let cutoff = (now.and_utc().timestamp() - history.retention_days * 86400) as f64;
        let expired = select_pruned(entries, cutoff, history.min_versions);
        if expired.is_empty() {
            return Ok(());
        }
        let metas: Vec<Option<String>> = redis::cmd("HMGET").arg(&keys.meta).arg(&expired).query_async(&mut db).await?;
        let mut group_members = Vec::new();
        for (version, meta) in expired.iter().zip(metas) {
            for group in meta.and_then(|m| read_meta(&m)).map(|m| m.groups).unwrap_or_default() {
                group_members.push(group_member(&group, *version));
            }
        }
        let snapshots: Vec<_> = expired.iter().map(|&v| self.snapshot_key(keys, v)).collect();
        let mut pipe = redis::pipe();
        pipe.atomic().del(snapshots).zrem(&keys.versions, &expired).hdel(&keys.meta, &expired);
        if !group_members.is_empty() {
            pipe.zrem(&keys.groups, group_members);
        }
        pipe.query_async::<()>(&mut db).await?;
        Ok(())
    }

    pub async fn template_ids(&self) -> Result<Vec<String>, Error> {
        let mut db = self.connection.clone();
        let mut ids: Vec<String> = db.smembers(self.index_key()).await?;
        ids.retain(|id| !id.is_empty());
        // .NET's ordinal order compares UTF-16 units.
        ids.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        Ok(ids)
    }

    /// Removes the document, its history and its index entry. The counter is bumped, not deleted, so every pod's
    /// cache misses and a recreated id never collides with an old entry.
    pub async fn delete(&self, id: &str) -> Result<bool, Error> {
        const DELETE: &str = r#"
local current = redis.call('GET', KEYS[2]) or ''
if current ~= ARGV[1] then return -1 end
local deleted = redis.call('DEL', KEYS[1])
for i = 4, #KEYS do redis.call('DEL', KEYS[i]) end
redis.call('INCR', KEYS[2])
redis.call('SREM', KEYS[3], ARGV[2])
return deleted
"#;
        let script = Script::new(DELETE);
        let keys = self.keys(id);
        let mut db = self.connection.clone();
        for _ in 0..DELETE_ATTEMPTS {
            let counter: Option<String> = db.get(&keys.version).await?;
            let versions: Vec<i64> = db.zrange(&keys.versions, 0, -1).await?;
            let mut invocation = script.prepare_invoke();
            invocation
                .key(&keys.document)
                .key(&keys.version)
                .key(self.index_key())
                .key(&keys.versions)
                .key(&keys.meta)
                .key(&keys.groups);
            for version in versions {
                invocation.key(self.snapshot_key(&keys, version));
            }
            let deleted: i32 = invocation.arg(counter.unwrap_or_default()).arg(id).invoke_async(&mut db).await?;
            if deleted >= 0 {
                return Ok(deleted == 1);
            }
        }
        Err(Error(format!("{id} changed on every one of {DELETE_ATTEMPTS} delete attempts")))
    }

    /// Retained versions, newest first.
    pub async fn versions(&self, id: &str, limit: usize, before: Option<i64>) -> Result<Vec<Summary>, Error> {
        let mut db = self.connection.clone();
        let keys = self.keys(id);
        let mut versions: Vec<i64> = db.zrange(&keys.versions, 0, -1).await?;
        versions.retain(|&v| before.is_none_or(|b| v < b));
        versions.sort_unstable_by(|a, b| b.cmp(a));
        versions.truncate(limit);
        self.summaries(&keys, &versions, true).await
    }

    /// The versions that changed a group, newest first, without reading any snapshot.
    pub async fn group_versions(
        &self,
        id: &str,
        group: &str,
        limit: usize,
        before: Option<i64>,
    ) -> Result<Vec<Summary>, Error> {
        let mut db = self.connection.clone();
        let keys = self.keys(id);
        let max = match before {
            Some(before) => format!("({}", group_member(group, before)),
            None => format!("({group}\u{1}"),
        };
        let members: Vec<String> = redis::cmd("ZREVRANGEBYLEX")
            .arg(&keys.groups)
            .arg(max)
            .arg(format!("[{group}\0"))
            .arg("LIMIT")
            .arg(0)
            .arg(limit)
            .query_async(&mut db)
            .await?;
        let mut versions: Vec<i64> =
            members.iter().filter_map(|m| m.get(group.len() + 1..).and_then(|v| v.parse().ok())).collect();
        if versions.is_empty() {
            return Ok(Vec::new());
        }
        let scores: Vec<Option<f64>> =
            redis::cmd("ZMSCORE").arg(&keys.versions).arg(&versions).query_async(&mut db).await?;
        let mut retained = scores.iter().map(Option::is_some);
        versions.retain(|_| retained.next().unwrap_or(false));
        self.summaries(&keys, &versions, false).await
    }

    /// From the version metadata; a version written before 2.1 has none and is read from its snapshot.
    async fn summaries(&self, keys: &Keys, versions: &[i64], legacy_fallback: bool) -> Result<Vec<Summary>, Error> {
        if versions.is_empty() {
            return Ok(Vec::new());
        }
        let mut db = self.connection.clone();
        let metas: Vec<Option<String>> = redis::cmd("HMGET").arg(&keys.meta).arg(versions).query_async(&mut db).await?;
        let mut summaries = Vec::with_capacity(versions.len());
        for (&version, meta) in versions.iter().zip(metas) {
            match meta.and_then(|m| read_meta(&m)) {
                Some(m) => summaries.push(Summary {
                    version,
                    updated_at: m.updated_at,
                    changed_by: m.changed_by,
                    groups: Some(m.groups),
                }),
                None if legacy_fallback => {
                    let text: Option<String> = db.get(self.snapshot_key(keys, version)).await?;
                    if let Some(document) = text.map(parse_template).transpose()? {
                        summaries.push(Summary {
                            version,
                            updated_at: document.updated_at,
                            changed_by: document.changed_by,
                            groups: None,
                        });
                    }
                }
                None => {}
            }
        }
        Ok(summaries)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn prune_keeps_the_version_in_force_at_the_cutoff_and_the_newest() {
        let versions = vec![(1, 1.0), (2, 2.0), (3, 3.0), (4, 30.0)];
        assert_eq!(super::select_pruned(versions.clone(), 10.0, 0), [2, 1]);
        assert_eq!(super::select_pruned(versions, 10.0, 3), [1]);
    }
}
