//! Data models persisted in the encrypted configuration file and exchanged
//! over the configuration / key HTTP APIs.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::web::protocol::{LocalSettings, ServerConfig};

/// Server-side settings persisted in the encrypted file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSettings {
    /// Saved SSH server configurations.
    pub servers: Vec<StoredServerConfig>,
    /// Saved SSH keypairs (public-key authentication).
    #[serde(default)]
    pub keys: Vec<StoredKey>,
    /// SSH host key fingerprints (SHA256 base64) by `user@host:port`, recorded
    /// on first connect and verified afterwards (TOFU, 安全审查 H2). `serde`
    /// default keeps configs written before this field existed readable.
    #[serde(default)]
    pub host_keys: std::collections::HashMap<String, String>,
    /// 「本机」条目(服务器面板里那行)的设置,见
    /// [`crate::web::protocol::LocalSettings`]。同样的 `serde` default 约定:
    /// 早于本字段的配置照常可读。
    #[serde(default)]
    pub local: LocalSettings,
    /// 命令片段(「命令片段」侧栏里用户保存的命令),全局共享、不分服务器。
    /// 与 `keys`/`host_keys` 同一个向后兼容约定:缺字段 = 空列表。
    #[serde(default)]
    pub snippets: Vec<CommandSnippet>,
    /// Optional RFC 6238 TOTP Base32 secret (2FA). Never sent to the browser
    /// after enrollment (`PublicSettings` only exposes `totp_enabled: bool`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp_secret: Option<String>,
    /// Danger-command guard rules (prompt before submitting destructive
    /// commands).
    #[serde(default)]
    pub danger_guard: DangerGuardConfig,
}

/// Configuration for the terminal high-risk command guard.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DangerGuardConfig {
    /// Whether the guard is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When true, only intercept on servers tagged `env == "prod"`.
    #[serde(default)]
    pub prod_only: bool,
    /// Regular expressions matched against submitted commands.
    #[serde(default = "default_danger_patterns")]
    pub patterns: Vec<String>,
}

fn default_true() -> bool {
    true
}

/// Built-in high-risk command regexes guarded by default.
pub fn default_danger_patterns() -> Vec<String> {
    vec![
        r"\brm\s+-[a-zA-Z]*[rf][a-zA-Z]*\s+(/|\*|~|\.\.)".into(),
        r"\bmkfs(\.[a-z0-9]+)?\b".into(),
        r"\bdd\s+.*\bof=/dev/".into(),
        r"\b(reboot|shutdown|poweroff|halt|init\s+[06])\b".into(),
        r"(?i)\bdrop\s+(database|table|schema)\b".into(),
        r"\biptables\s+-F\b".into(),
    ]
}

impl Default for DangerGuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            prod_only: false,
            patterns: default_danger_patterns(),
        }
    }
}

/// Active browser login session metadata for the Settings session manager.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthSessionInfo {
    /// Opaque session identifier (never the raw cookie token).
    pub id: String,
    /// Login Unix timestamp (seconds).
    pub created_at: u64,
    /// Client IP address recorded at login.
    pub ip: String,
    /// Truncated User-Agent string.
    pub user_agent: String,
    /// True if this session is the caller's own cookie.
    pub current: bool,
}

/// 一条保存下来的命令片段:自动 id(前端生成 UUID,缺失时服务端补)+ 命令本身。
///
/// 只存命令原文,不存服务器/终端身份 —— 片段是**全局**的,同一个片段可以键入到
/// 任意终端(见 开发记录文档 §四「命令片段」)。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandSnippet {
    /// Stable identifier (browser-generated UUID); used as the list key and by
    /// the delete/rename operations.
    #[serde(default)]
    pub id: String,
    /// The command text as the user typed it (may span several lines).
    pub command: String,
}

/// 命令片段数量上限(安全审查 M4 同思路:防止 PUT
/// 一个无界列表把内存/配置文件撑爆)。
const MAX_SNIPPETS: usize = 2000;
/// 单条片段的字符数上限。命令片段是给人看的短命令,不是脚本仓库。
const MAX_SNIPPET_CHARS: usize = 8000;

/// Browser-facing configuration snapshot returned by `GET /api/config` and
/// `POST /api/config/import`. Deliberately excludes `keys` (which hold raw
/// OpenSSH PEM private keys — keys are served exclusively via `/api/keys` as
/// [`KeyInfo`]) and `host_keys`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicSettings {
    /// Saved SSH server configurations.
    pub servers: Vec<StoredServerConfig>,
    /// Local-machine settings.
    pub local: LocalSettings,
    /// Saved command snippets.
    pub snippets: Vec<CommandSnippet>,
    /// Whether TOTP two-factor authentication is currently enabled.
    pub totp_enabled: bool,
    /// High-risk command guard rules.
    pub danger_guard: DangerGuardConfig,
}

impl From<&ServerSettings> for PublicSettings {
    fn from(settings: &ServerSettings) -> Self {
        Self {
            servers: settings.servers.clone(),
            local: settings.local.clone(),
            snippets: settings.snippets.clone(),
            totp_enabled: settings.totp_secret.is_some(),
            danger_guard: settings.danger_guard.clone(),
        }
    }
}

/// The body of `PUT /api/config`, the browser's only settings write.
///
/// Deliberately narrower than [`ServerSettings`]: the payload carries only the
/// sections the browser UI owns, and every optional one means "leave the stored
/// value alone" when absent. SSH keys are managed exclusively via `/api/keys`
/// and are never overwritten through `PUT /api/config`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSettingsRequest {
    /// Saved SSH server configurations (the whole list; the browser owns it).
    #[serde(default)]
    pub servers: Vec<StoredServerConfig>,
    /// 「本机」设置;`None` = 不改动已存的值。
    #[serde(default)]
    pub local: Option<LocalSettings>,
    /// 命令片段;`None` = 不改动已存的值,`Some(vec![])` = **清空**。
    #[serde(default)]
    pub snippets: Option<Vec<CommandSnippet>>,
    /// 高危命令防护规则;`None` = 不改动已存的值。
    #[serde(default)]
    pub danger_guard: Option<DangerGuardConfig>,
}

/// A persisted SSH keypair (Ed25519). The private key stays server-side inside
/// the encrypted config file and is never sent to the browser — only the
/// public parts ([`KeyInfo`]) are exposed over the API.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredKey {
    /// Stable identifier referenced by `ServerConfig::key_id`.
    pub id: String,
    /// User-facing name.
    pub name: String,
    /// OpenSSH public key line (`ssh-ed25519 AAAA… comment`).
    pub public_key: String,
    /// SHA256 fingerprint for display.
    pub fingerprint: String,
    /// OpenSSH-format PEM private key.
    pub private_key: String,
}

/// Public key info returned to the browser (never the private key).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyInfo {
    /// Stable identifier referenced by `ServerConfig::key_id`.
    pub id: String,
    /// User-facing name.
    pub name: String,
    /// OpenSSH public key line (`ssh-ed25519 AAAA… comment`).
    pub public_key: String,
    /// SHA256 fingerprint for display.
    pub fingerprint: String,
}

impl KeyInfo {
    pub(super) fn from_key(key: &StoredKey) -> Self {
        Self {
            id: key.id.clone(),
            name: key.name.clone(),
            public_key: key.public_key.clone(),
            fingerprint: key.fingerprint.clone(),
        }
    }
}

/// Summary of the configuration store (no password needed to obtain).
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    /// Path of the encrypted config file.
    pub path: String,
    /// Number of configured servers.
    pub server_count: usize,
    /// Number of saved SSH keys.
    pub key_count: usize,
}

/// One configured server, safe for CLI display (no password or private key).
#[derive(Debug, Clone, Serialize)]
pub struct ServerRow {
    /// Stable identifier.
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// SSH host.
    pub host: String,
    /// SSH port.
    pub port: u16,
    /// SSH username.
    pub username: String,
    /// `"password"` or `"key"`.
    pub auth: String,
    /// ID of the saved key used when `auth == "key"`.
    pub key_id: Option<String>,
    /// Whether a password is stored in the encrypted config.
    pub has_password: bool,
    /// Whether a proxy is configured.
    pub has_proxy: bool,
    /// Number of jump hosts in the chain.
    pub jumps: usize,
}

/// A persisted SSH server configuration. The id is kept outside the WebSocket
/// configuration so it can be used by the browser as a stable list key while
/// the serialized fields remain flat and compatible with `ServerConfig`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredServerConfig {
    /// Stable browser-side identifier.
    pub id: String,
    /// SSH connection fields.
    #[serde(flatten)]
    pub config: ServerConfig,
}

/// 规整一次 `PUT /api/config` 带来的命令片段列表。
///
/// 三件事,都是**服务端**该做而前端不能保证的(前端可以旧版本、可以被改):
/// 空白命令丢掉、缺 id 的补一个、超上限时报错而不是静默截断(静默截断会让用户
/// 以为存上了)。顺序保持用户给的顺序(列表顺序就是侧栏显示顺序)。
pub(super) fn normalize_snippets(snippets: Vec<CommandSnippet>) -> Result<Vec<CommandSnippet>> {
    if snippets.len() > MAX_SNIPPETS {
        bail!("命令片段数量超过上限（{MAX_SNIPPETS}）");
    }
    Ok(snippets
        .into_iter()
        .filter_map(|mut s| {
            if s.command.trim().is_empty() {
                return None;
            }
            if s.command.chars().count() > MAX_SNIPPET_CHARS {
                s.command = s.command.chars().take(MAX_SNIPPET_CHARS).collect();
            }
            if s.id.trim().is_empty() {
                s.id = sshweb_core::rand_alphanumeric(16);
            }
            Some(s)
        })
        .collect())
}
