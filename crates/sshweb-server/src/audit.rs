//! Lightweight operation audit log (in-memory ring buffer + append-only JSONL
//! file alongside the encrypted config). Never logs passwords or private keys.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Maximum number of recent audit entries retained in memory for the web UI.
const MAX_RING_ENTRIES: usize = 500;
/// Maximum byte length of the `detail` field per entry so logs stay bounded.
const MAX_DETAIL_CHARS: usize = 300;

/// One recorded operational event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    /// Monotonic event sequence id.
    pub id: u64,
    /// Unix timestamp in seconds.
    pub time: u64,
    /// Source IP (empty for internal/WS events when unavailable).
    #[serde(default)]
    pub ip: String,
    /// Event category (`auth.login`, `ssh.connect`, `sftp.remove`, `ops.batch`,
    /// …).
    pub action: String,
    /// Affected target (server key, file path, session name, …).
    #[serde(default)]
    pub target: String,
    /// Short human-readable summary (never carries credentials).
    #[serde(default)]
    pub detail: String,
    /// Whether the operation succeeded.
    pub ok: bool,
}

/// Thread-safe audit logger backed by a bounded ring buffer and an optional
/// JSONL file (`sshweb-audit.log` in the same directory as the config file).
pub struct AuditLog {
    next_id: AtomicU64,
    entries: Mutex<VecDeque<AuditEntry>>,
    file_path: Option<PathBuf>,
}

impl AuditLog {
    /// Create an audit log backed by `<config_dir>/sshweb-audit.log`,
    /// preloading up to the latest [`MAX_RING_ENTRIES`] records if the file
    /// exists.
    pub fn for_config_path(config_path: &Path) -> Self {
        let audit_path = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("sshweb-audit.log"))
            .unwrap_or_else(|| PathBuf::from("sshweb-audit.log"));
        let mut loaded = VecDeque::with_capacity(MAX_RING_ENTRIES);
        let mut max_id = 0u64;
        if let Ok(content) = fs::read_to_string(&audit_path) {
            for line in content.lines() {
                if let Ok(entry) = serde_json::from_str::<AuditEntry>(line) {
                    max_id = max_id.max(entry.id);
                    if loaded.len() >= MAX_RING_ENTRIES {
                        loaded.pop_front();
                    }
                    loaded.push_back(entry);
                }
            }
        }
        Self {
            next_id: AtomicU64::new(max_id + 1),
            entries: Mutex::new(loaded),
            file_path: Some(audit_path),
        }
    }

    /// Record an operational event into the in-memory ring and append it as a
    /// single JSON line to the audit file (best-effort, never fails callers).
    pub fn record(
        &self,
        ip: impl Into<String>,
        action: impl Into<String>,
        target: impl Into<String>,
        detail: impl Into<String>,
        ok: bool,
    ) {
        let mut detail = detail.into();
        if detail.chars().count() > MAX_DETAIL_CHARS {
            detail = detail.chars().take(MAX_DETAIL_CHARS).collect();
            detail.push('…');
        }
        let entry = AuditEntry {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            time: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            ip: ip.into(),
            action: action.into(),
            target: target.into(),
            detail,
            ok,
        };

        let line = serde_json::to_string(&entry).ok();
        {
            let mut ring = self.entries.lock();
            if ring.len() >= MAX_RING_ENTRIES {
                ring.pop_front();
            }
            ring.push_back(entry);
        }

        if let (Some(path), Some(line)) = (&self.file_path, line) {
            let _ = append_jsonl(path, &line);
        }
    }

    /// Return recent audit entries, newest first.
    pub fn recent(&self, limit: usize) -> Vec<AuditEntry> {
        let ring = self.entries.lock();
        let take = limit.min(ring.len());
        ring.iter().rev().take(take).cloned().collect()
    }

    /// Export all in-memory entries as newline-delimited JSON (oldest first).
    pub fn export_jsonl(&self) -> String {
        let ring = self.entries.lock();
        let mut out = String::new();
        for entry in ring.iter() {
            if let Ok(line) = serde_json::to_string(entry) {
                out.push_str(&line);
                out.push('\n');
            }
        }
        out
    }
}

fn append_jsonl(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    writeln!(file, "{line}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_log_persists_and_caps_ring() {
        let dir = std::env::temp_dir().join(format!("sshweb-audit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.enc");

        let log = AuditLog::for_config_path(&cfg);
        log.record("127.0.0.1", "auth.login", "web", "login ok", true);
        log.record("127.0.0.1", "sftp.remove", "/tmp/a", "deleted", true);

        let recent = log.recent(10);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].action, "sftp.remove");
        assert_eq!(recent[1].action, "auth.login");

        // Reloading from disk recovers persisted entries.
        let reloaded = AuditLog::for_config_path(&cfg);
        assert_eq!(reloaded.recent(10).len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }
}
