use crate::{Error, Result, config::Config};
use serde::{Deserialize, Serialize};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingConfig {
    pub access: AccessLogConfig,
    pub error: ErrorLogConfig,
}
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AccessLogConfig {
    pub enabled: bool,
    pub format: AccessFormat,
    pub output: LogOutput,
}
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ErrorLogConfig {
    pub enabled: bool,
    pub level: LogLevel,
    pub format: ErrorFormat,
    pub output: LogOutput,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessFormat {
    #[default]
    Json,
    Combined,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorFormat {
    #[default]
    Json,
    Text,
}
/// Syslog/NGINX priority order: a threshold includes all more severe messages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum LogLevel {
    Emerg,
    Alert,
    Crit,
    Error,
    #[default]
    Warn,
    Notice,
    Info,
    Debug,
}
impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Emerg => "emerg",
            Self::Alert => "alert",
            Self::Crit => "crit",
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Notice => "notice",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogOutput {
    pub queue_capacity: usize,
    pub flush_interval_ms: u64,
    pub targets: Vec<LogTarget>,
}
impl Default for LogOutput {
    fn default() -> Self {
        Self {
            queue_capacity: 4096,
            flush_interval_ms: 100,
            targets: Vec::new(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum LogTarget {
    File {
        path: PathBuf,
        #[serde(default = "default_max_bytes")]
        max_bytes: u64,
        #[serde(default = "default_interval")]
        interval_secs: u64,
        #[serde(default = "default_keep")]
        keep: u16,
    },
    Stdout,
    Stderr,
    /// RFC 5424 over UDP. Use a local collector for durable/TLS forwarding.
    Syslog {
        address: SocketAddr,
        #[serde(default = "default_facility")]
        facility: u8,
        #[serde(default = "default_tag")]
        tag: String,
    },
}
fn default_max_bytes() -> u64 {
    100 * 1024 * 1024
}
fn default_interval() -> u64 {
    86400
}
fn default_keep() -> u16 {
    7
}
fn default_facility() -> u8 {
    23
}
fn default_tag() -> String {
    "restai".into()
}

pub(crate) fn backup(path: &Path, index: u16) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{index}"));
    name.into()
}
fn normalized(path: &Path) -> std::io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    fn resolve(path: &Path) -> std::io::Result<PathBuf> {
        if let Ok(real) = path.canonicalize() {
            return Ok(real);
        }
        let Some(parent) = path.parent() else {
            return Ok(path.to_owned());
        };
        let mut resolved = resolve(parent)?;
        match path.components().next_back() {
            Some(std::path::Component::ParentDir) => {
                resolved.pop();
            }
            Some(std::path::Component::Normal(name)) => resolved.push(name),
            _ => {}
        }
        Ok(resolved)
    }
    resolve(&absolute)
}
pub(crate) fn same_file(a: &Path, b: &Path) -> std::io::Result<bool> {
    if normalized(a)? == normalized(b)? {
        return Ok(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (a.metadata(), b.metadata()) {
            return Ok(a.dev() == b.dev() && a.ino() == b.ino());
        }
    }
    Ok(false)
}
impl LoggingConfig {
    pub fn file_paths(&self) -> impl Iterator<Item = &Path> {
        self.access
            .output
            .targets
            .iter()
            .chain(&self.error.output.targets)
            .filter_map(|t| match t {
                LogTarget::File { path, .. } => Some(path.as_path()),
                _ => None,
            })
    }
    pub(crate) fn resolve_paths(&mut self, base: &Path) {
        for t in self
            .access
            .output
            .targets
            .iter_mut()
            .chain(&mut self.error.output.targets)
        {
            if let LogTarget::File { path, .. } = t
                && path.is_relative()
            {
                *path = base.join(&*path);
            }
        }
    }
    pub(crate) fn validate(&self, c: &Config) -> Result<()> {
        let protected: Vec<_> = c
            .observability
            .report_file
            .iter()
            .chain(c.portal.iter().map(|p| &p.journal))
            .chain(
                c.access
                    .iter()
                    .filter_map(|a| a.accounting.as_ref().map(|a| &a.journal)),
            )
            .collect();
        let mut paths = std::collections::HashSet::new();
        #[cfg(unix)]
        let mut inodes = std::collections::HashSet::new();
        let mut claim = |path: &Path| -> Result<()> {
            if !paths.insert(normalized(path)?) {
                return Err(Error::Config("log files/backups must not overlap each other, telemetry or accounting journals".into()));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if let Ok(m) = path.metadata()
                    && !inodes.insert((m.dev(), m.ino()))
                {
                    return Err(Error::Config(
                        "log file inode overlaps another sink or journal".into(),
                    ));
                }
            }
            Ok(())
        };
        // Protected files may intentionally name the same accounting journal.
        let mut claimed_protected = Vec::new();
        for path in protected {
            if !claimed_protected
                .iter()
                .any(|other: &&Path| same_file(path, other).unwrap_or(false))
            {
                claim(path)?;
                claimed_protected.push(path.as_path());
            }
        }
        for (enabled, output) in [
            (self.access.enabled, &self.access.output),
            (self.error.enabled, &self.error.output),
        ] {
            if !(1..=65536).contains(&output.queue_capacity)
                || !(1..=60000).contains(&output.flush_interval_ms)
                || output.targets.len() > 8
                || (enabled && output.targets.is_empty())
            {
                return Err(Error::Config("logging requires 1..=8 targets when enabled, queue_capacity 1..=65536 and flush_interval_ms 1..=60000".into()));
            }
            for (index, target) in output.targets.iter().enumerate() {
                if output.targets[..index].contains(target) {
                    return Err(Error::Config("duplicate logging target".into()));
                }
                match target {
                    LogTarget::File {
                        path,
                        max_bytes,
                        interval_secs,
                        keep,
                    } => {
                        if path.file_name().is_none()
                            || path.as_os_str().is_empty()
                            || *keep > 1000
                            || (*max_bytes == 0 && *interval_secs == 0)
                            || *interval_secs > 31536000
                        {
                            return Err(Error::Config("invalid log file path/rotation (keep <= 1000, enable size or time rotation, interval <= 1 year)".into()));
                        }
                        for n in 0..=*keep {
                            let candidate = if n == 0 {
                                path.clone()
                            } else {
                                backup(path, n)
                            };
                            claim(&candidate)?;
                        }
                    }
                    LogTarget::Syslog {
                        address,
                        facility,
                        tag,
                    } if address.port() == 0
                        || *facility > 23
                        || tag.is_empty()
                        || tag.len() > 48
                        || !tag
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)) =>
                    {
                        return Err(Error::Config("invalid syslog address/facility/tag".into()));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}
