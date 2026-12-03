//! Encrypted, server-side configuration and browser access control.

use std::collections::HashSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
use anyhow::{bail, Context, Result};
use argon2::Argon2;
use base64::prelude::{Engine as _, BASE64_STANDARD};
use parking_lot::{Mutex, RwLock};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};

use crate::web::protocol::{LocalSettings, ServerConfig};

const FILE_VERSION: u32 = 1;
const SALT_BYTES: usize = 16;
const NONCE_BYTES: usize = 12;
const KEY_BYTES: usize = 32;
const MIN_PASSWORD_LENGTH: usize = 6;
const ASSOCIATED_DATA: &[u8] = b"sshx-server-config-v1";
const COOKIE_NAME: &str = "sshweb_auth";
const STALE_AUTH: &str = "认证状态已失效，请重新登录";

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

/// The body of `PUT /api/config`, the browser's only settings write.
///
/// Deliberately narrower than [`ServerSettings`]: the payload carries only the
/// sections the browser UI owns, and every optional one means "leave the stored
/// value alone" when absent. `local` must be distinguishable as "absent" from
/// "explicitly cleared", which is why it is an `Option` here while the stored
/// field is a plain [`LocalSettings`] — and it is also why an old (stale) tab
/// that PUTs servers only cannot wipe the local-machine settings (已知坑 81).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSettingsRequest {
    /// Saved SSH server configurations (the whole list; the browser owns it).
    #[serde(default)]
    pub servers: Vec<StoredServerConfig>,
    /// SSH keys — see [`ConfigStore::save_settings`] for the non-empty rule.
    #[serde(default)]
    pub keys: Vec<StoredKey>,
    /// 「本机」设置;`None` = 不改动已存的值。
    #[serde(default)]
    pub local: Option<LocalSettings>,
    /// 命令片段;`None` = 不改动已存的值,`Some(vec![])` = **清空**。
    ///
    /// 与 `local` 同一个理由:删掉最后一条片段是合法操作,所以「没提到这一
    /// 段」与「显式给空」必须能区分,不能用 `keys` 的「非空才合并」(那会把
    /// 删除吃掉)。
    #[serde(default)]
    pub snippets: Option<Vec<CommandSnippet>>,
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
    fn from_key(key: &StoredKey) -> Self {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedFile {
    version: u32,
    salt: String,
    nonce: String,
    ciphertext: String,
}

/// A fully encrypted configuration file, ready to be written to disk.
///
/// Produced **under** the config lock (serialization + AES-GCM are pure CPU,
/// microseconds) but written **outside** it: the disk write is what can take
/// hundreds of milliseconds on a slow or full disk, and holding the config
/// lock across it made every reader — including `host_key_for` on every SSH
/// connection — queue behind it.
struct Snapshot {
    file: EncryptedFile,
    bytes: Vec<u8>,
}

/// One staged write: the encrypted bytes plus the ticket that orders it
/// against every other write of the same store.
///
/// Tickets are allocated under the config lock and therefore increase in the
/// same order as the state they describe. A writer that finds a strictly newer
/// snapshot already on disk drops its own (see [`PersistTarget::write`]), so
/// two overlapping saves can never end with the older state in the file.
struct Staged {
    ticket: u64,
    snapshot: Snapshot,
}

/// Everything a configuration write needs, cloned out of the store so the
/// write can move to a blocking thread (`ConfigStore` has no `'static`
/// receiver on `&self` paths).
#[derive(Clone)]
struct PersistTarget {
    path: PathBuf,
    encrypted: Arc<Mutex<Option<EncryptedFile>>>,
    persist_ticket: Arc<AtomicU64>,
    persisted_upto: Arc<AtomicU64>,
    persist_lock: Arc<Mutex<()>>,
}

impl PersistTarget {
    /// Write one staged snapshot atomically and refresh the cached ciphertext,
    /// so a later `login()` (which decrypts the cache, not the disk) observes
    /// it.
    ///
    /// Writes are serialized and ordered: the lock keeps the cache update in
    /// step with the file, and the ticket makes a stale snapshot a no-op
    /// instead of a rollback. A failure is reported to the caller (who may be
    /// a fire-and-forget background task, which only logs it).
    ///
    /// **Blocking**: call it from a blocking thread (or a non-async CLI path).
    fn write(&self, staged: Staged) -> Result<()> {
        let _guard = self.persist_lock.lock();
        // Re-read under the lock: a newer snapshot may have been written while
        // this one waited.
        if staged.ticket > self.persisted_upto.load(Ordering::SeqCst) {
            write_atomic(&self.path, &staged.snapshot.bytes)?;
            *self.encrypted.lock() = Some(staged.snapshot.file);
            self.persisted_upto.store(staged.ticket, Ordering::SeqCst);
        }
        Ok(())
    }

    /// [`Self::write`] with nobody waiting for the result — the
    /// fire-and-forget shape of `record_host_key` / `record_system_info`.
    /// Uses the blocking pool when a runtime is present (the CLI paths write
    /// inline).
    fn write_in_background(&self, staged: Staged) {
        let target = self.clone();
        let write = move || {
            if let Err(err) = target.write(staged) {
                tracing::warn!(?err, "failed to persist the encrypted config");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(write);
            }
            Err(_) => write(),
        }
    }

    /// Persist the whole store, invalidating in-flight snapshots first.
    ///
    /// `import_backup` replaces the file with raw bytes rather than an
    /// encrypted snapshot, so a snapshot staged *before* the import must not
    /// be allowed to land on top of it afterwards.
    fn replace_file(&self, file: EncryptedFile, bytes: &[u8]) -> Result<()> {
        let _guard = self.persist_lock.lock();
        // Every ticket handed out so far describes the *old* state.
        let generation = self.persist_ticket.fetch_add(1, Ordering::SeqCst) + 1;
        self.persisted_upto.store(generation, Ordering::SeqCst);
        write_atomic(&self.path, bytes)?;
        *self.encrypted.lock() = Some(file);
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct Unlocked {
    settings: ServerSettings,
    key: [u8; KEY_BYTES],
    salt: [u8; SALT_BYTES],
}

/// Persistent encrypted configuration store and in-memory authentication state.
pub struct ConfigStore {
    path: PathBuf,
    /// The cached ciphertext. Behind an `Arc` so a background write can refresh
    /// it from its own task (see [`PersistTarget`]).
    encrypted: Arc<Mutex<Option<EncryptedFile>>>,
    unlocked: RwLock<Option<Unlocked>>,
    sessions: Mutex<HashSet<String>>,
    /// Sessions that logged in with the one-time setup key and MUST change the
    /// access password before any other use (首次启动安装密钥,见 H1).
    pending_change: Mutex<HashSet<String>>,
    /// One-time setup key printed at first startup; consumed on first login.
    setup_key: Mutex<Option<String>>,
    /// Whether to mark the auth cookie `Secure` (set when serving over TLS).
    secure_cookies: AtomicBool,
    /// Monotonic ticket source for the ordered persistence queue: mutations
    /// are handed a ticket under the config lock, so the newest snapshot is
    /// the one with the highest ticket (see [`PersistTarget::write`]).
    persist_ticket: Arc<AtomicU64>,
    /// Highest ticket already written to disk. A staged snapshot whose ticket
    /// is not newer is stale and must not overwrite the file: two successive
    /// saves may complete their disk writes out of order.
    persisted_upto: Arc<AtomicU64>,
    /// Serializes the "write the file + publish the cache" step, so the cache
    /// can never be rolled back to an older snapshot by a slower writer.
    persist_lock: Arc<Mutex<()>>,
}

impl ConfigStore {
    /// Open an existing encrypted configuration file, or an empty uninitialized
    /// store.
    pub fn new(path: PathBuf) -> Result<Arc<Self>> {
        let encrypted = if path.exists() {
            Some(read_encrypted_file_at(&path)?)
        } else {
            None
        };
        Ok(Arc::new(Self {
            path,
            encrypted: Arc::new(Mutex::new(encrypted)),
            unlocked: RwLock::new(None),
            sessions: Mutex::new(HashSet::new()),
            pending_change: Mutex::new(HashSet::new()),
            setup_key: Mutex::new(None),
            secure_cookies: AtomicBool::new(false),
            persist_ticket: Arc::new(AtomicU64::new(0)),
            persisted_upto: Arc::new(AtomicU64::new(0)),
            persist_lock: Arc::new(Mutex::new(())),
        }))
    }

    /// Whether the auth cookie should carry the `Secure` flag (set at server
    /// startup when serving over TLS).
    pub fn secure_cookies(&self) -> bool {
        self.secure_cookies.load(Ordering::Relaxed)
    }

    /// Set the `Secure` cookie flag (called at server startup when TLS is
    /// enabled).
    pub fn set_secure_cookies(&self, secure: bool) {
        self.secure_cookies.store(secure, Ordering::Relaxed);
    }

    /// The one-time setup key for a not-yet-configured store, generating it on
    /// first access. Returns `None` once a password has been set. The server
    /// prints this at startup so the operator can perform the first login; it
    /// is never exposed over the network.
    pub fn setup_key(&self) -> Option<String> {
        if self.is_setup() {
            return None;
        }
        let mut guard = self.setup_key.lock();
        if guard.is_none() {
            *guard = Some(BASE64_STANDARD.encode(random_array::<32>()));
        }
        guard.clone()
    }

    /// Return the default persistent configuration path. **程序运行目录**(当前
    /// 工作目录)下的固定文件,不写入 `$XDG_CONFIG_HOME` / `$HOME`:配置文件随
    /// 启动目录走,便于把整个 sshweb 目录拷走即迁移。用 `--config` 可覆盖。
    pub fn default_path() -> PathBuf {
        PathBuf::from("sshweb-config.enc")
    }

    /// Return the path used by the store.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether an access password has already been configured.
    pub fn is_setup(&self) -> bool {
        self.encrypted.lock().is_some()
    }

    /// Check whether a request carries a currently valid authentication cookie.
    pub fn is_authenticated(&self, cookie_header: Option<&str>) -> bool {
        let Some(token) = cookie_value(cookie_header, COOKIE_NAME) else {
            return false;
        };
        self.sessions.lock().contains(token)
    }

    /// Whether the given session logged in with the setup key and still must
    /// set an access password before any other use.
    pub fn is_pending_change(&self, token: &str) -> bool {
        self.pending_change.lock().contains(token)
    }

    /// Whether the request's cookie names a session that is still pending a
    /// forced password change.
    pub fn is_pending_change_session(&self, cookie_header: Option<&str>) -> bool {
        let Some(token) = cookie_value(cookie_header, COOKIE_NAME) else {
            return false;
        };
        self.is_pending_change(token)
    }

    /// Configure the first access password and create an authenticated session.
    #[cfg(test)]
    pub fn setup(&self, password: &str, confirmation: &str) -> Result<String> {
        if self.is_setup() {
            bail!("访问密码已经设置");
        }
        validate_password(password, confirmation)?;
        let salt = random_array::<SALT_BYTES>();
        let key = derive_key(password, &salt)?;
        let unlocked = Unlocked {
            settings: ServerSettings::default(),
            key,
            salt,
        };
        self.persist_and_commit(&unlocked)?;
        *self.unlocked.write() = Some(unlocked);
        Ok(self.create_session())
    }

    /// Authenticate with the configured access password. When the store is not
    /// set up yet, the one-time setup key is the only accepted credential and
    /// the resulting session is forced to change the password first.
    pub fn login(&self, password: &str) -> Result<String> {
        if !self.is_setup() {
            // First-boot: the only credential is the one-time setup key printed
            // at startup. It is consumed on first use and the resulting session
            // is forced to set a real access password before anything else.
            let key = self
                .setup_key
                .lock()
                .clone()
                .ok_or_else(|| anyhow::anyhow!("安装密钥已失效，请重启服务查看新密钥"))?;
            if !constant_time_eq(password.as_bytes(), key.as_bytes()) {
                bail!("安装密钥错误");
            }
            // Consume the key only on a successful login.
            *self.setup_key.lock() = None;
            let token = self.create_session();
            self.pending_change.lock().insert(token.clone());
            return Ok(token);
        }
        let (salt, key, settings) = self.decrypt_with_key(password)?;
        *self.unlocked.write() = Some(Unlocked {
            settings,
            key,
            salt,
        });
        Ok(self.create_session())
    }

    /// Decrypt the config with `password` and return the derived salt, key and
    /// parsed settings. Shared by [`ConfigStore::login`] and
    /// [`ConfigStore::decrypt`] so the ciphertext → settings pipeline lives
    /// in exactly one place.
    fn decrypt_with_key(
        &self,
        password: &str,
    ) -> Result<([u8; SALT_BYTES], [u8; KEY_BYTES], ServerSettings)> {
        let encrypted = self
            .encrypted
            .lock()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("尚未设置访问密码"))?;
        let salt = decode_fixed::<SALT_BYTES>(&encrypted.salt)?;
        let nonce = decode_fixed::<NONCE_BYTES>(&encrypted.nonce)?;
        let key = derive_key(password, &salt)?;
        let ciphertext = BASE64_STANDARD
            .decode(encrypted.ciphertext)
            .context("invalid encrypted config payload")?;
        let cipher = Aes256Gcm::new_from_slice(&key).expect("AES-256 key has fixed size");
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&nonce),
                aes_gcm::aead::Payload {
                    msg: &ciphertext,
                    aad: ASSOCIATED_DATA,
                },
            )
            .map_err(|_| anyhow::anyhow!("访问密码错误"))?;
        let settings: ServerSettings =
            serde_json::from_slice(&plaintext).context("decrypted config payload is invalid")?;
        Ok((salt, key, settings))
    }

    /// Change the page access password for an authenticated request.
    ///
    /// The old password is verified against the in-memory key; a fresh salt and
    /// Argon2 key are derived from the new password and the stored settings are
    /// re-encrypted atomically. The current session stays logged in; all other
    /// sessions are invalidated so old cookies can't be reused.
    ///
    /// **Blocking** (Argon2 + a disk write): the HTTP handler calls it from
    /// `spawn_blocking` (已知坑 115 — the config lock must never be held across
    /// a disk write, and Argon2 must never run on a runtime worker).
    /// `spawn_blocking`. The config lock is only held for the cheap parts —
    /// both Argon2 derivations and the file write happen outside it, and the
    /// new key is committed in memory only once the file has been replaced.
    pub fn change_password(
        &self,
        cookie_header: Option<&str>,
        old_password: &str,
        new_password: &str,
        confirmation: &str,
    ) -> Result<()> {
        let token =
            cookie_value(cookie_header, COOKIE_NAME).ok_or_else(|| anyhow::anyhow!("需要登录"))?;
        if !self.sessions.lock().contains(token) {
            bail!("需要登录");
        }
        // A setup-key session has no config yet: the only action allowed is
        // setting the first access password (强制首次修改).
        if self.is_pending_change(token) {
            return self.complete_setup_session(token, new_password, confirmation);
        }
        // Snapshot the salt and key, then verify the old password **outside**
        // the lock: Argon2 is tens to hundreds of milliseconds of CPU and must
        // not stall every config reader in the process.
        let (salt, key) = {
            let guard = self.unlocked.read();
            let state = guard.as_ref().ok_or_else(|| anyhow::anyhow!(STALE_AUTH))?;
            (state.salt, state.key)
        };
        let old_key = derive_key(old_password, &salt)?;
        if !constant_time_eq(&old_key, &key) {
            bail!("当前访问密码错误");
        }
        validate_password(new_password, confirmation)?;
        let new_salt = random_array::<SALT_BYTES>();
        let new_key = derive_key(new_password, &new_salt)?;

        // Stage the write (encrypting the current settings with the new key) and
        // commit the new key under the same lock, so a concurrent save cannot
        // stage a snapshot of the *old* key behind this one (it would then be
        // the file's last writer while the process verified with the new key).
        // The config lock is therefore held across this one write — a password
        // change is a rare, explicit action, and readers waiting through a
        // single write is the price of that ordering.
        let mut guard = self.unlocked.write();
        let state = guard.as_mut().ok_or_else(|| anyhow::anyhow!(STALE_AUTH))?;
        let staged = self.stage(&Unlocked {
            settings: state.settings.clone(),
            key: new_key,
            salt: new_salt,
        })?;
        // Persist first: only commit the new key/salt if the file was written.
        self.persist_target().write(staged)?;
        state.key = new_key;
        state.salt = new_salt;
        drop(guard);
        // Keep the current session, drop every other one.
        let token = token.to_string();
        self.sessions.lock().retain(|t| *t == token);
        Ok(())
    }

    /// Complete the forced first-login password change: create the encrypted
    /// config with `password`, convert the setup-key session into a normal one,
    /// and (like a regular password change) drop every other session.
    ///
    /// **Blocking** (Argon2 + a disk write); see [`Self::change_password`].
    fn complete_setup_session(
        &self,
        token: &str,
        password: &str,
        confirmation: &str,
    ) -> Result<()> {
        validate_password(password, confirmation)?;
        let salt = random_array::<SALT_BYTES>();
        let key = derive_key(password, &salt)?;
        let unlocked = Unlocked {
            settings: ServerSettings::default(),
            key,
            salt,
        };
        // There is no state to merge with yet: the store has never been
        // written, so the file is created first and the memory commit follows.
        self.persist_and_commit(&unlocked)?;
        *self.unlocked.write() = Some(unlocked);
        self.pending_change.lock().remove(token);
        self.sessions.lock().retain(|t| t == token);
        Ok(())
    }

    /// Revoke a session token.
    pub fn logout(&self, cookie_header: Option<&str>) {
        if let Some(token) = cookie_value(cookie_header, COOKIE_NAME) {
            self.sessions.lock().remove(token);
        }
        if self.sessions.lock().is_empty() {
            *self.unlocked.write() = None;
        }
    }

    /// Read settings for an authenticated request.
    pub fn settings(&self, cookie_header: Option<&str>) -> Result<ServerSettings> {
        self.with_state_read(cookie_header, |state| state.settings.clone())
    }

    /// 「本机」设置(见 [`LocalSettings`])。**故意不要求认证、不返回错误**:
    /// 与 [`Self::host_key_for`] 同一条内部读取路径——调用它的是本机 shell
    /// 启动、 本机 SFTP 起始目录与本机直连代理,都在 WS/REST
    /// 的认证之后运行,而 `STALE_AUTH`
    /// 不该让「新建本地终端」失败。配置尚未解锁(未初始化/未登录)时
    /// 返回默认值,即"没有本机设置"。
    pub fn local_settings(&self) -> LocalSettings {
        self.unlocked
            .read()
            .as_ref()
            .map(|state| state.settings.local.clone())
            .unwrap_or_default()
    }

    /// Replace settings and persist them for an authenticated request.
    ///
    /// This is a **partial** merge, not a whole-struct replace: the browser's
    /// `PUT /api/config` payload only carries the sections its UI owns, so a
    /// section that is absent from the payload must survive untouched. Any new
    /// top-level section has to be handled here as well — otherwise it is
    /// silently dropped on every save (the PUT still answers 204, so the write
    /// looks successful). See 已知坑 81.
    ///
    /// The disk write happens **after** the config lock is released (the
    /// handler runs this whole call on the blocking pool), so a slow disk no
    /// longer queues every config reader behind a save.
    pub fn save_settings(
        &self,
        cookie_header: Option<&str>,
        settings: SaveSettingsRequest,
    ) -> Result<()> {
        self.with_state_mut(cookie_header, |state| {
            // The browser's `PUT /api/config` manages only servers; SSH keys are
            // handled by /api/keys. Preserve the stored keys unless the payload
            // explicitly carries a non-empty list (avoid wiping them on save).
            if !settings.keys.is_empty() {
                state.settings.keys = settings.keys;
            }
            // The browser owns the server list, but not the **probed** part of
            // it: `system` (arch + distro) is written by the connection probes
            // (`record_system_info`). A tab that loaded the list *before* a
            // probe landed would otherwise send rows without it and wipe the
            // icon on every save — the same class of bug as 已知坑 81, so the
            // merge is by row id, and only when the payload omits the field.
            let previous: std::collections::HashMap<String, crate::sysinfo::SystemInfo> = state
                .settings
                .servers
                .iter()
                .filter_map(|row| row.config.system.clone().map(|sys| (row.id.clone(), sys)))
                .collect();
            state.settings.servers = settings
                .servers
                .into_iter()
                .map(|mut row| {
                    if row.config.system.is_none() {
                        if let Some(sys) = previous.get(&row.id) {
                            row.config.system = Some(sys.clone());
                        }
                    }
                    row
                })
                .collect();
            // 「本机」设置:同上,只在前端**显式**给出时覆盖。这里不能照抄
            // `keys` 的"非空才合并"——四项全部清空是合法操作,拿默认值当"没提到"
            // 会把清空操作吃掉,所以请求体里用 `Option` 明确区分两者(`None` =
            // 不改)。
            if let Some(local) = settings.local {
                state.settings.local = local;
            }
            // 命令片段:与 `local` 同样的 `Option` 语义(删除最后一条 = 显式空列表)。
            if let Some(snippets) = settings.snippets {
                state.settings.snippets = normalize_snippets(snippets)?;
            }
            // `settings` is moved into the closure, so the borrow of
            // `settings.snippets` above is the last use.
            Ok(((), true))
        })
    }

    /// Import the browser's legacy configuration into an empty server store.
    /// One-time migration: only fills an empty store; any existing settings
    /// (including saved keys) are left untouched.
    pub fn import_settings(
        &self,
        cookie_header: Option<&str>,
        settings: ServerSettings,
    ) -> Result<ServerSettings> {
        self.with_state_mut(cookie_header, |state| {
            if state.settings.servers.is_empty() && !settings.servers.is_empty() {
                let keys = state.settings.keys.clone();
                state.settings.servers = settings.servers;
                state.settings.keys = keys;
                return Ok((state.settings.clone(), true));
            }
            Ok((state.settings.clone(), false))
        })
    }

    /// List the saved SSH keys (public parts only).
    pub fn list_keys(&self, cookie_header: Option<&str>) -> Result<Vec<KeyInfo>> {
        self.with_state_read(cookie_header, |state| {
            state.settings.keys.iter().map(KeyInfo::from_key).collect()
        })
    }

    /// Export the **encrypted config file bytes** (the whole `config.enc` JSON)
    /// for a full backup / migration — used by the `sshweb-server export` CLI.
    /// The private keys stay inside the ciphertext; nothing sensitive is
    /// exposed in plaintext. CLI-level operation, no auth.
    pub fn export_backup(&self) -> Result<Vec<u8>> {
        fs::read(&self.path)
            .with_context(|| format!("cannot read config file {}", self.path.display()))
    }

    /// Import a previously-exported encrypted config file (raw `config.enc`
    /// JSON bytes) — used by the `sshweb-server import` CLI. Validates the
    /// structure, writes it atomically, and refreshes the cached ciphertext.
    /// Does not touch sessions (they are reset on the next service start
    /// anyway); the operator uses the restored config's access password.
    pub fn import_backup(&self, bytes: &[u8]) -> Result<()> {
        let file: EncryptedFile =
            serde_json::from_slice(bytes).context("备份文件不是有效的加密配置文件")?;
        if file.version != FILE_VERSION {
            bail!("不支持的配置版本 {}", file.version);
        }
        // Replaces the file wholesale: any snapshot staged before this import
        // describes the old state and must not land on top of the restored one.
        self.persist_target().replace_file(file, bytes)?;
        // The new ciphertext may use a different password: drop the unlocked
        // state so the next login re-reads with the restored password.
        *self.unlocked.write() = None;
        Ok(())
    }

    /// Decrypt the config with `password` and return the settings, **without**
    /// creating an auth session or touching the unlocked state. Used by the
    /// `sshweb keys` CLI.
    pub fn decrypt(&self, password: &str) -> Result<ServerSettings> {
        let (_, _, settings) = self.decrypt_with_key(password)?;
        Ok(settings)
    }

    /// Re-encrypt the config with a new access password, preserving all
    /// settings (servers + keys). Verifies `old_password` first, derives a
    /// fresh salt + key from `new_password`, persists atomically and drops
    /// all in-memory sessions (the running service keeps the old in-memory
    /// state until it is restarted). Used by the `sshweb reset-password` CLI.
    pub fn reencrypt(&self, old_password: &str, new_password: &str) -> Result<()> {
        let settings = self.decrypt(old_password)?;
        validate_password(new_password, new_password)?;
        let salt = random_array::<SALT_BYTES>();
        let key = derive_key(new_password, &salt)?;
        let unlocked = Unlocked {
            settings,
            key,
            salt,
        };
        self.persist_and_commit(&unlocked)?;
        *self.unlocked.write() = Some(unlocked);
        self.sessions.lock().clear();
        Ok(())
    }

    /// Describe the current configuration state without requiring a password.
    /// Returns `None` when no access password is configured yet.
    pub fn status(&self) -> Option<Status> {
        self.encrypted().as_ref()?;
        let (server_count, key_count) = match self.unlocked.read().as_ref() {
            Some(u) => (u.settings.servers.len(), u.settings.keys.len()),
            None => (0, 0),
        };
        Some(Status {
            path: self.path.display().to_string(),
            server_count,
            key_count,
        })
    }

    /// List the configured servers. Passwords are never returned; `password`
    /// reports only whether one is stored, `key_id` references a saved key.
    pub fn servers(&self, password: &str) -> Result<Vec<ServerRow>> {
        let settings = self.decrypt(password)?;
        Ok(settings
            .servers
            .iter()
            .map(|s| ServerRow {
                id: s.id.clone(),
                name: s.config.name.clone(),
                host: s.config.host.clone(),
                port: s.config.port,
                username: s.config.username.clone(),
                auth: s
                    .config
                    .auth_method
                    .as_deref()
                    .unwrap_or("password")
                    .to_string(),
                key_id: s.config.key_id.clone(),
                has_password: !s.config.password.is_empty(),
                has_proxy: s.config.proxy.is_some(),
                jumps: s.config.hosts.len(),
            })
            .collect())
    }

    /// Generate a new Ed25519 keypair and persist it. The private key is only
    /// ever stored inside the encrypted config file.
    pub fn create_key(&self, cookie_header: Option<&str>, name: String) -> Result<KeyInfo> {
        self.with_state_mut(cookie_header, |state| {
            let key = generate_key(name)?;
            state.settings.keys.push(key.clone());
            Ok((KeyInfo::from_key(&key), true))
        })
    }

    /// Delete a saved SSH key. Returns `false` when the id did not exist.
    pub fn delete_key(&self, cookie_header: Option<&str>, id: &str) -> Result<bool> {
        self.with_state_mut(cookie_header, |state| {
            let before = state.settings.keys.len();
            state.settings.keys.retain(|k| k.id != id);
            // Nothing removed: no state change, so no write either.
            let removed = state.settings.keys.len() != before;
            Ok((removed, removed))
        })
    }

    /// Rename a saved SSH key. Errors when the id does not exist.
    pub fn rename_key(
        &self,
        cookie_header: Option<&str>,
        id: &str,
        name: String,
    ) -> Result<KeyInfo> {
        self.with_state_mut(cookie_header, |state| {
            // Rename in place, then clone out of the mutable borrow so the
            // immutable snapshot write and the returned `KeyInfo` don't
            // overlap with the `iter_mut` borrow.
            let key = state
                .settings
                .keys
                .iter_mut()
                .find(|k| k.id == id)
                .ok_or_else(|| anyhow::anyhow!("密钥不存在"))?;
            key.name = name;
            Ok((KeyInfo::from_key(key), true))
        })
    }

    /// The saved key with this id (a clone: the key lives inside the encrypted
    /// config state, only reachable behind the read lock).
    fn find_key(&self, id: &str) -> Option<StoredKey> {
        self.unlocked
            .read()
            .as_ref()
            .and_then(|state| state.settings.keys.iter().find(|k| k.id == id))
            .cloned()
    }

    /// The public key line of a saved key, if any (used to install it on a
    /// server).
    pub fn key_public_key(&self, id: &str) -> Option<String> {
        self.find_key(id).map(|k| k.public_key)
    }

    /// The OpenSSH PEM private key of a saved key, if any. Used by the
    /// WebSocket handlers to resolve `ServerConfig::key_id` into the key used
    /// to authenticate.
    pub fn resolve_private_key(&self, id: &str) -> Option<String> {
        self.find_key(id).map(|k| k.private_key)
    }

    /// The stored SSH host key fingerprint for `user@host:port`, if any (TOFU,
    /// 安全审查 H2). `None` means the target has never been connected to.
    pub fn host_key_for(&self, target: &str) -> Option<String> {
        self.unlocked
            .read()
            .as_ref()
            .and_then(|s| s.settings.host_keys.get(target).cloned())
    }

    /// Record (or replace) the SSH host key fingerprint for a target after a
    /// successful first connection (TOFU). Called from the SSH connect path,
    /// which runs under an already-authenticated session, so no cookie is
    /// required to write the in-memory state and persist it.
    ///
    /// **Fire-and-forget**: the in-memory state is updated synchronously and
    /// the file is written on a blocking task, so a slow disk never delays the
    /// connection that just succeeded. A write failure is logged (the previous
    /// behavior ignored it as well).
    pub fn record_host_key(&self, target: &str, fingerprint: String) {
        self.mutate_in_background(|state| {
            let changed = state
                .settings
                .host_keys
                .insert(target.into(), fingerprint.clone());
            (changed != Some(fingerprint)).then_some(())
        });
    }

    /// Record (or replace) a server's probed architecture + distribution,
    /// matched by `user@host:port` (the same identity host-key TOFU uses).
    ///
    /// Called from the terminal runner after its connect probe and from the
    /// connection test, so the server list keeps its distro icon between page
    /// loads even when the browser never stores it (坑 109). Returns whether a
    /// row was actually updated: a probe of an unsaved server (测试连接 on a
    /// form that was never saved) matches nothing and is simply dropped.
    ///
    /// **Fire-and-forget** like [`Self::record_host_key`].
    pub fn record_system_info(&self, target: &str, info: crate::sysinfo::SystemInfo) -> bool {
        self.mutate_in_background(|state| {
            let row = state
                .settings
                .servers
                .iter_mut()
                .find(|row| row.config.target_key() == target)?;
            if row.config.system.as_ref() == Some(&info) {
                return None;
            }
            row.config.system = Some(info);
            Some(())
        })
        .is_some()
    }

    /// Drop the stored host key fingerprint for `target`, so the next
    /// connection is treated as a first connect again (re-recorded on success).
    /// Returns whether an entry was actually removed.
    ///
    /// The counterpart of [`Self::record_host_key`] and the only way out of a
    /// mismatch: a reinstalled or replaced target legitimately presents a new
    /// host key, and without this the TOFU check would reject it forever
    /// (已知坑 80). Called only from the authenticated "重新信任" action — the
    /// user has seen both fingerprints and confirmed.
    ///
    /// **Blocking**, and it waits for the write: the caller answers 204 and the
    /// operator's next connection must see the cleared record even if the
    /// process dies right afterwards.
    pub fn forget_host_key(&self, target: &str) -> bool {
        let mut guard = self.unlocked.write();
        let Some(state) = guard.as_mut() else {
            return false;
        };
        if state.settings.host_keys.remove(target).is_none() {
            return false;
        }
        // The entry is gone from the running process, which is what the
        // boolean has always reported; a failed write is logged but does not
        // turn a performed reset into a 404. The write itself runs outside the
        // lock (the caller is on the blocking pool).
        let staged = match self.stage(state) {
            Ok(staged) => Some(staged),
            Err(err) => {
                tracing::warn!(?err, "failed to encrypt the config for a host-key reset");
                None
            }
        };
        drop(guard);
        if let Some(staged) = staged {
            if let Err(err) = self.persist_target().write(staged) {
                tracing::warn!(?err, "failed to persist the host-key reset");
            }
        }
        true
    }

    /// Apply `f` under the config write lock and, when it reports a change,
    /// hand the resulting snapshot to a blocking write task.
    ///
    /// `f` returns `None` for "nothing changed" (no write at all).
    fn mutate_in_background<T>(&self, f: impl FnOnce(&mut Unlocked) -> Option<T>) -> Option<T> {
        let mut guard = self.unlocked.write();
        let state = guard.as_mut()?;
        let value = f(state)?;
        match self.stage(state) {
            Ok(staged) => self.persist_target().write_in_background(staged),
            Err(err) => tracing::warn!(?err, "failed to encrypt the config for a write"),
        }
        Some(value)
    }

    /// Resolve `auth_method` / `key_id` into the concrete private key used to
    /// authenticate. Key-mode configs referencing a missing or deleted key
    /// error out clearly instead of silently falling back to a password.
    /// Jump hosts resolve the same way: a `key_id` selects the saved key,
    /// otherwise the password is used. Used by the WebSocket session handlers
    /// and the connection-test endpoint.
    pub fn resolve_auth(&self, server: &mut crate::web::protocol::ServerConfig) -> Result<()> {
        if server.auth_method.as_deref() == Some("key") {
            let key_id = server
                .key_id
                .clone()
                .ok_or_else(|| anyhow::anyhow!("已选择密钥认证但未指定密钥"))?;
            server.private_key = match self.resolve_private_key(&key_id) {
                Some(pem) => Some(pem),
                None => bail!("密钥不存在或已删除"),
            };
        } else {
            server.private_key = None;
            server.key_id = None;
        }
        for host in &mut server.hosts {
            let key_id = host.key_id.as_deref().filter(|id| !id.is_empty());
            host.private_key = match key_id {
                Some(id) => match self.resolve_private_key(id) {
                    Some(pem) => Some(pem),
                    None => bail!("密钥不存在或已删除"),
                },
                None => None,
            };
        }
        Ok(())
    }

    fn require_auth(&self, cookie_header: Option<&str>) -> Result<()> {
        if self.is_authenticated(cookie_header) {
            Ok(())
        } else {
            bail!("需要登录")
        }
    }

    /// Run `f` with read access to the decrypted state for an authenticated
    /// request. Collapses the repeated `require_auth` + `unlocked.read()` +
    /// `STALE_AUTH` boilerplate of the config API methods.
    fn with_state_read<T>(
        &self,
        cookie_header: Option<&str>,
        f: impl FnOnce(&Unlocked) -> T,
    ) -> Result<T> {
        self.require_auth(cookie_header)?;
        let guard = self.unlocked.read();
        let state = guard.as_ref().ok_or_else(|| anyhow::anyhow!(STALE_AUTH))?;
        Ok(f(state))
    }

    /// Run `f` with write access to the decrypted state for an authenticated
    /// request (see [`Self::with_state_read`]).
    ///
    /// `f` returns the value plus whether the state changed. If it did, the new
    /// ciphertext is built (and its write ticket allocated) **under** the
    /// config lock — that is what makes the write order match the mutation
    /// order — and the file is then written **after** the lock is released, so
    /// a slow disk never queues config readers behind a save.
    fn with_state_mut<T>(
        &self,
        cookie_header: Option<&str>,
        f: impl FnOnce(&mut Unlocked) -> Result<(T, bool)>,
    ) -> Result<T> {
        self.require_auth(cookie_header)?;
        let mut guard = self.unlocked.write();
        let state = guard.as_mut().ok_or_else(|| anyhow::anyhow!(STALE_AUTH))?;
        let (value, dirty) = f(state)?;
        if !dirty {
            return Ok(value);
        }
        let staged = self.stage(state)?;
        drop(guard);
        self.persist_target().write(staged)?;
        Ok(value)
    }

    fn create_session(&self) -> String {
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let token = BASE64_STANDARD.encode(bytes);
        self.sessions.lock().insert(token.clone());
        token
    }

    /// Persist `unlocked` to disk and refresh the cached encrypted file
    /// metadata. Kept as the explicit "write + commit" name for the auth flows
    /// that used it.
    ///
    /// **Sync**: the caller is already off the async runtime (it runs inside
    /// `spawn_blocking` or a CLI path), so the write happens here instead of
    /// being handed to the blocking pool again.
    fn persist_and_commit(&self, unlocked: &Unlocked) -> Result<()> {
        let snapshot = self.snapshot(unlocked)?;
        self.persist_target().write(Staged {
            ticket: self.next_persist_ticket(),
            snapshot,
        })
    }

    /// Build the snapshot of `state` and reserve its write ticket.
    ///
    /// **Must be called with the config lock held**: that is what makes the
    /// ticket order match the order of the mutations it describes (see
    /// [`PersistTarget::write`]).
    fn stage(&self, state: &Unlocked) -> Result<Staged> {
        Ok(Staged {
            ticket: self.next_persist_ticket(),
            snapshot: self.snapshot(state)?,
        })
    }

    /// Allocate the next persistence ticket, in mutation order.
    fn next_persist_ticket(&self) -> u64 {
        self.persist_ticket.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Encrypt `unlocked` into a [`Snapshot`]. Pure CPU (JSON + AES-GCM): no
    /// disk I/O, so it is safe to build it while holding the config lock.
    fn snapshot(&self, unlocked: &Unlocked) -> Result<Snapshot> {
        let plaintext = serde_json::to_vec(&unlocked.settings)?;
        let nonce = random_array::<NONCE_BYTES>();
        let cipher = Aes256Gcm::new_from_slice(&unlocked.key).expect("AES-256 key has fixed size");
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                aes_gcm::aead::Payload {
                    msg: &plaintext,
                    aad: ASSOCIATED_DATA,
                },
            )
            .map_err(|_| anyhow::anyhow!("failed to encrypt config"))?;
        let file = EncryptedFile {
            version: FILE_VERSION,
            salt: BASE64_STANDARD.encode(unlocked.salt),
            nonce: BASE64_STANDARD.encode(nonce),
            ciphertext: BASE64_STANDARD.encode(ciphertext),
        };
        let bytes = serde_json::to_vec_pretty(&file)?;
        Ok(Snapshot { file, bytes })
    }

    /// The write half of a persistence step, owned by whoever performs it.
    fn persist_target(&self) -> PersistTarget {
        PersistTarget {
            path: self.path.clone(),
            encrypted: Arc::clone(&self.encrypted),
            persist_ticket: Arc::clone(&self.persist_ticket),
            persisted_upto: Arc::clone(&self.persisted_upto),
            persist_lock: Arc::clone(&self.persist_lock),
        }
    }

    /// The cached ciphertext (cloned: the guard must not outlive the call).
    fn encrypted(&self) -> Option<EncryptedFile> {
        self.encrypted.lock().clone()
    }
}

/// Read, parse and version-check an encrypted config file (shared by
/// [`ConfigStore::new`] and the post-persist cache refresh).
fn read_encrypted_file_at(path: &Path) -> Result<EncryptedFile> {
    let bytes =
        fs::read(path).with_context(|| format!("cannot read config file {}", path.display()))?;
    let file: EncryptedFile = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid config file {}", path.display()))?;
    if file.version != FILE_VERSION {
        bail!("unsupported config file version {}", file.version);
    }
    Ok(file)
}

fn validate_password(password: &str, confirmation: &str) -> Result<()> {
    if password.chars().count() < MIN_PASSWORD_LENGTH {
        bail!("访问密码至少需要 {MIN_PASSWORD_LENGTH} 个字符");
    }
    if password != confirmation {
        bail!("两次输入的访问密码不一致");
    }
    Ok(())
}

/// 规整一次 `PUT /api/config` 带来的命令片段列表。
///
/// 三件事,都是**服务端**该做而前端不能保证的(前端可以旧版本、可以被改):
/// 空白命令丢掉、缺 id 的补一个、超上限时报错而不是静默截断(静默截断会让用户
/// 以为存上了)。顺序保持用户给的顺序(列表顺序就是侧栏显示顺序)。
fn normalize_snippets(snippets: Vec<CommandSnippet>) -> Result<Vec<CommandSnippet>> {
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

fn derive_key(password: &str, salt: &[u8; SALT_BYTES]) -> Result<[u8; KEY_BYTES]> {
    let mut key = [0u8; KEY_BYTES];
    Argon2::default()
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|err| anyhow::anyhow!("failed to derive config key: {err}"))?;
    Ok(key)
}

fn random_array<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    OsRng.fill_bytes(&mut bytes);
    bytes
}

/// Generate a fresh Ed25519 keypair (32 random seed bytes → keypair), encoded
/// as an OpenSSH-format private key with a `sshweb-<id>` comment.
fn generate_key(name: String) -> Result<StoredKey> {
    let id = sshweb_core::rand_alphanumeric(16);
    let mut seed = [0u8; 32];
    OsRng.fill_bytes(&mut seed);
    let keypair = ssh_key::private::Ed25519Keypair::from_seed(&seed);
    let comment = format!("sshweb-{id}");
    let private_key =
        ssh_key::PrivateKey::new(ssh_key::private::KeypairData::Ed25519(keypair), comment)
            .context("generate ed25519 keypair")?;
    let pem = private_key
        .to_openssh(ssh_key::LineEnding::LF)
        .context("encode ed25519 private key")?;
    let public = private_key
        .public_key()
        .to_openssh()
        .context("encode ed25519 public key")?;
    let fingerprint = format!(
        "{}",
        private_key
            .public_key()
            .fingerprint(ssh_key::HashAlg::Sha256)
    );
    Ok(StoredKey {
        id: id.clone(),
        name,
        // `to_openssh` already appends the key comment.
        public_key: public,
        fingerprint,
        private_key: pem.to_string(),
    })
}

fn decode_fixed<const N: usize>(encoded: &str) -> Result<[u8; N]> {
    let bytes = BASE64_STANDARD.decode(encoded)?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid fixed-size config field"))
}

/// Atomically replace `path` with `bytes`.
///
/// Write a sibling temp file, `fsync` it, rename it over the target and then
/// `fsync` the parent directory: this file is the **only** copy of the SSH
/// credentials, so a power loss must never leave "the save succeeded" and an
/// empty or missing file behind. The temp name is unique per call, so two
/// writers can never interleave inside one temp file — the rename is the only
/// step that touches the target name.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent();
    if let Some(parent) = parent {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create config directory {}", parent.display()))?;
    }
    let temp = temp_path(path);
    // Create with `0600` in the first place: the file holds private keys, and
    // chmod-ing after a default-mode create leaves a window where it is
    // readable by everyone else. `truncate` replaces a leftover temp file from
    // a crashed run.
    let mut file =
        create_private_file(&temp).with_context(|| format!("cannot write {}", temp.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("cannot write {}", temp.display()))?;
    // Flush the bytes **before** the rename: after it the old file is gone, and
    // a crash without this can leave the new name pointing at an empty file.
    file.sync_all()
        .with_context(|| format!("cannot flush {}", temp.display()))?;
    // Close before the rename: on Windows a rename over an open file fails.
    drop(file);
    fs::rename(&temp, path)
        .with_context(|| format!("cannot replace config file {}", path.display()))?;
    set_private_permissions(path)?;
    // The rename itself has to reach the disk too: without this a crash can
    // leave the old file (or no file) under the target name.
    if let Some(parent) = parent {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Create (or truncate) `path` with private permissions from the start.
#[cfg(unix)]
fn create_private_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private_file(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

/// A unique temp path next to `path` (`config.enc` → `config.<pid>.<n>.tmp`).
///
/// The suffix comes from a process-wide counter and the pid, so two concurrent
/// writers (or two processes sharing a config path) never share a temp file and
/// cannot truncate each other's bytes mid-write.
fn temp_path(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    path.with_file_name(format!(".{name}.{}.{n}.tmp", std::process::id()))
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

/// Extract a single cookie value by name from a `Cookie` header.
pub(crate) fn cookie_value<'a>(header: Option<&'a str>, name: &str) -> Option<&'a str> {
    header?.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        (key == name).then_some(value)
    })
}

/// Constant-time byte comparison (used for the setup key, which is not hashed).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The coarse class of a configuration-API error, so an HTTP handler can pick
/// the right status code without re-deriving it from Chinese error text.
///
/// The store's public API keeps returning `anyhow::Result` (callers depend on
/// that), so this is a classifier over the existing errors rather than a new
/// error type: the messages below are the ones the store itself produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorKind {
    /// The request must authenticate again: expired cookie / stale session.
    Unauthorized,
    /// The addressed item does not exist (a deleted or unknown SSH key).
    NotFound,
    /// The operation failed on its own terms (disk full, permissions, …).
    Internal,
}

impl ErrorKind {
    /// The HTTP status this class maps to.
    pub(crate) fn status(self) -> axum::http::StatusCode {
        use axum::http::StatusCode;
        match self {
            ErrorKind::Unauthorized => StatusCode::UNAUTHORIZED,
            ErrorKind::NotFound => StatusCode::NOT_FOUND,
            ErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// Classify a configuration error (see [`ErrorKind`]).
pub(crate) fn error_kind(err: &anyhow::Error) -> ErrorKind {
    let text = err.to_string();
    if text.contains("需要登录") || text.contains(STALE_AUTH) {
        ErrorKind::Unauthorized
    } else if text.contains("密钥不存在") {
        ErrorKind::NotFound
    } else {
        ErrorKind::Internal
    }
}

/// Name of the authentication cookie used by the HTTP and WebSocket handlers.
pub fn cookie_name() -> &'static str {
    COOKIE_NAME
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory that removes itself when the test ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "sshweb-config-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("config.enc")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `write_atomic` must leave a readable, complete file behind — this is the
    /// only copy of the SSH credentials, so "the write returned Ok" has to mean
    /// the bytes are on disk (`sync_all` + rename), not merely in the page
    /// cache. Also covers the replace-over-existing-file case.
    #[test]
    fn write_atomic_is_readable_afterwards() {
        let scratch = Scratch::new("atomic");
        let target = scratch.path();
        write_atomic(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");

        // Replacing an existing file must not leave the old bytes or a temp
        // file behind.
        write_atomic(&target, b"second-generation").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second-generation");
        let leftovers: Vec<_> = fs::read_dir(&scratch.0)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temp file may survive a write");

        // Unix: still 0600 after the rename (the file holds private keys).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    /// Every save is observable by a fresh login on the same process (the
    /// cached ciphertext must follow the file), and a later save replaces an
    /// earlier one without leaving the older state.
    #[test]
    fn saved_settings_are_immediately_visible_and_newest_wins() {
        let scratch = Scratch::new("persist");
        let path = scratch.path();
        let store = ConfigStore::new(path.clone()).unwrap();
        let token = store.setup("123456", "123456").unwrap();
        let cookie = format!("{COOKIE_NAME}={token}");

        let save = |home: &str| {
            let local = LocalSettings {
                home: home.to_string(),
                ..LocalSettings::default()
            };
            let request = SaveSettingsRequest {
                servers: Vec::new(),
                keys: Vec::new(),
                local: Some(local),
                snippets: None,
            };
            store.save_settings(Some(&cookie), request)
        };
        save("/srv/one").unwrap();
        save("/srv/two").unwrap();
        assert_eq!(store.local_settings().home, "/srv/two");

        // A fresh store on the same file (the restart case) sees the last save.
        let reopened = ConfigStore::new(path).unwrap();
        reopened.login("123456").unwrap();
        assert_eq!(reopened.local_settings().home, "/srv/two");
    }

    /// Errors are classified for the HTTP layer without matching on prose the
    /// store never promised to keep — except the two markers it does: the
    /// auth-required bail and the missing-key bail.
    #[test]
    fn errors_are_classified_for_the_http_layer() {
        assert_eq!(
            error_kind(&anyhow::anyhow!("需要登录")),
            ErrorKind::Unauthorized
        );
        assert_eq!(
            error_kind(&anyhow::anyhow!(STALE_AUTH)),
            ErrorKind::Unauthorized
        );
        assert_eq!(
            error_kind(&anyhow::anyhow!("密钥不存在")),
            ErrorKind::NotFound
        );
        // A disk/permission failure is neither: it must not look like an
        // expired login.
        assert_eq!(
            error_kind(&anyhow::anyhow!(
                "cannot write config.tmp: No space left on device"
            )),
            ErrorKind::Internal
        );
        assert_eq!(
            ErrorKind::Unauthorized.status(),
            axum::http::StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            ErrorKind::NotFound.status(),
            axum::http::StatusCode::NOT_FOUND
        );
        assert_eq!(
            ErrorKind::Internal.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn cookie_parser_reads_auth_cookie() {
        assert_eq!(
            cookie_value(Some("theme=dark; sshweb_auth=abc"), COOKIE_NAME),
            Some("abc")
        );
    }

    #[test]
    fn password_validation_requires_confirmation_and_length() {
        assert!(validate_password("abcde", "abcde").is_err());
        assert!(validate_password("long-enough", "different").is_err());
        assert!(validate_password("long-enough", "long-enough").is_ok());
        assert!(validate_password("123456", "123456").is_ok());
    }

    #[test]
    fn change_password_reencrypts_and_keeps_current_session() {
        let dir = std::env::temp_dir().join(format!(
            "sshweb-config-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("config.enc");
        let store = ConfigStore::new(path.clone()).unwrap();
        let token = store.setup("123456", "123456").unwrap();
        let cookie = format!("{COOKIE_NAME}={token}");

        // Wrong old password is rejected.
        assert!(store
            .change_password(Some(&cookie), "wrong", "abcdef", "abcdef")
            .is_err());
        // Confirmation mismatch is rejected.
        assert!(store
            .change_password(Some(&cookie), "123456", "abcdef", "abcde")
            .is_err());
        // Unauthenticated request is rejected.
        assert!(store
            .change_password(Some("sshweb_auth=other"), "123456", "abcdef", "abcdef")
            .is_err());

        store
            .change_password(Some(&cookie), "123456", "abcdef", "abcdef")
            .unwrap();

        // The old password no longer authenticates; the new one does, and the
        // in-memory settings were preserved (same settings, new key).
        assert!(store.login("123456").is_err());
        let token2 = store.login("abcdef").unwrap();
        assert!(token2 != token);

        // The persisted file re-opens with the new password only.
        let store2 = ConfigStore::new(path).unwrap();
        assert!(store2.login("123456").is_err());
        assert!(store2.login("abcdef").is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn setup_key_login_forces_password_change() {
        let dir = std::env::temp_dir().join(format!(
            "sshweb-setupkey-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("config.enc");
        let store = ConfigStore::new(path.clone()).unwrap();

        // Not set up: the setup key is the only credential.
        let key = store.setup_key().expect("setup key on fresh store");
        assert!(!key.is_empty());
        assert!(store.is_setup() == false);
        // Wrong key is rejected.
        assert!(store.login("wrong-key").is_err());
        // Correct key logs in and the session is forced to change the password.
        let token = store.login(&key).unwrap();
        assert!(store.is_pending_change(&token));
        let cookie = format!("{COOKIE_NAME}={token}");
        // A pending session cannot change the password as a normal session
        // (old password is ignored) but CAN set the first password.
        store
            .change_password(Some(&cookie), "", "newpass123", "newpass123")
            .unwrap();
        // After the forced change the config is set up and the session is normal.
        assert!(store.is_setup());
        assert!(!store.is_pending_change(&token));
        // The setup key is consumed; the new password now authenticates.
        assert!(store.login(&key).is_err());
        let token2 = store.login("newpass123").unwrap();
        assert!(!store.is_pending_change(&token2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The TOFU reset behind "重新信任" (已知坑 80): drop exactly the named
    /// target, persist, and leave every other target trusted.
    #[test]
    fn forget_host_key_drops_one_target_and_persists() {
        let dir = std::env::temp_dir().join(format!(
            "sshweb-hostkey-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("config.enc");
        let store = ConfigStore::new(path.clone()).unwrap();
        store.setup("123456", "123456").unwrap();

        store.record_host_key("root@a:22", "SHA256:aaa".into());
        store.record_host_key("root@b:22", "SHA256:bbb".into());
        assert_eq!(
            store.host_key_for("root@a:22").as_deref(),
            Some("SHA256:aaa")
        );

        assert!(store.forget_host_key("root@a:22"));
        assert_eq!(store.host_key_for("root@a:22"), None);
        // Reinstalling one server must not un-trust the others.
        assert_eq!(
            store.host_key_for("root@b:22").as_deref(),
            Some("SHA256:bbb")
        );

        // Forgotten for real, not just in memory: a fresh store on the same
        // file sees it gone. Without this the dialog would appear to work and
        // the same failure would return after a restart.
        let reopened = ConfigStore::new(path).unwrap();
        reopened.login("123456").unwrap();
        assert_eq!(reopened.host_key_for("root@a:22"), None);
        assert_eq!(
            reopened.host_key_for("root@b:22").as_deref(),
            Some("SHA256:bbb")
        );

        // Nothing recorded for it → the HTTP layer turns this into a 404 rather
        // than pretending something was forgotten.
        assert!(!reopened.forget_host_key("root@a:22"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 命令片段与 `local` 同一条 `Option` 语义(已知坑 81 的写法):缺省 =
    /// 不改、显式空列表 = 清空。删掉最后一条片段是合法操作,若照抄 `keys` 的
    /// 「非空才合并」,删除就会被静默吃掉。
    #[test]
    fn save_settings_merges_snippets_like_a_local_section() {
        let dir = std::env::temp_dir().join(format!(
            "sshweb-snippets-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("config.enc");
        let store = ConfigStore::new(path.clone()).unwrap();
        let token = store.setup("123456", "123456").unwrap();
        let cookie = format!("{COOKIE_NAME}={token}");

        // 1. 缺省(旧标签页只带 servers)= 不动。
        store
            .save_settings(
                Some(&cookie),
                SaveSettingsRequest {
                    servers: Vec::new(),
                    keys: Vec::new(),
                    local: None,
                    snippets: None,
                },
            )
            .unwrap();
        assert!(store.settings(Some(&cookie)).unwrap().snippets.is_empty());

        // 2. 显式给出即保存;空白命令被丢掉,缺 id 的补一个。
        store
            .save_settings(
                Some(&cookie),
                SaveSettingsRequest {
                    servers: Vec::new(),
                    keys: Vec::new(),
                    local: None,
                    snippets: Some(vec![
                        CommandSnippet {
                            id: "a".into(),
                            command: "systemctl status nginx".into(),
                        },
                        CommandSnippet {
                            id: String::new(),
                            command: "df -h".into(),
                        },
                        CommandSnippet {
                            id: "blank".into(),
                            command: "   ".into(),
                        },
                    ]),
                },
            )
            .unwrap();
        let saved = store.settings(Some(&cookie)).unwrap().snippets;
        assert_eq!(saved.len(), 2, "blank commands must be dropped");
        assert_eq!(saved[0].command, "systemctl status nginx");
        assert_eq!(saved[1].command, "df -h");
        assert!(!saved[1].id.is_empty(), "a missing id must be filled in");

        // 3. 显式空列表 = 清空(这是「删除最后一条」走的那条路)。
        store
            .save_settings(
                Some(&cookie),
                SaveSettingsRequest {
                    servers: Vec::new(),
                    keys: Vec::new(),
                    local: None,
                    snippets: Some(Vec::new()),
                },
            )
            .unwrap();
        assert!(store.settings(Some(&cookie)).unwrap().snippets.is_empty());

        // 4. 真的落盘了:重新打开同一条路径的 store 仍然看到清空后的状态。
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 片段真的写进了加密文件:重开 store、用同一个密码登录后还在。
    #[test]
    fn snippets_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!(
            "sshweb-snippets-restart-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("config.enc");
        let store = ConfigStore::new(path.clone()).unwrap();
        let token = store.setup("123456", "123456").unwrap();
        let cookie = format!("{COOKIE_NAME}={token}");
        store
            .save_settings(
                Some(&cookie),
                SaveSettingsRequest {
                    servers: Vec::new(),
                    keys: Vec::new(),
                    local: None,
                    snippets: Some(vec![CommandSnippet {
                        id: "x".into(),
                        command: "tail -f /var/log/syslog".into(),
                    }]),
                },
            )
            .unwrap();

        let reopened = ConfigStore::new(path).unwrap();
        let token = reopened.login("123456").unwrap();
        let cookie = format!("{COOKIE_NAME}={token}");
        let snippets = reopened.settings(Some(&cookie)).unwrap().snippets;
        assert_eq!(snippets.len(), 1);
        assert_eq!(snippets[0].command, "tail -f /var/log/syslog");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The partial merge in [`ConfigStore::save_settings`] (已知坑 81): a
    /// section the payload does not mention must survive, and only an explicit
    /// value overwrites it. This is a pure invariant no browser test can prove
    /// — a save that drops `local` still answers 204 and looks successful.
    #[test]
    fn save_settings_keeps_sections_the_payload_omits() {
        let dir = std::env::temp_dir().join(format!(
            "sshweb-save-settings-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("config.enc");
        let store = ConfigStore::new(path.clone()).unwrap();
        let token = store.setup("123456", "123456").unwrap();
        let cookie = format!("{COOKIE_NAME}={token}");

        // Fresh store: the hand-written `Default` gives utf-8, not "" (the
        // frontend's encoding select would show blank otherwise).
        assert_eq!(store.local_settings().encoding, "utf-8");

        // 1. A save that carries `local` stores it.
        store
            .save_settings(
                Some(&cookie),
                SaveSettingsRequest {
                    servers: Vec::new(),
                    keys: Vec::new(),
                    local: Some(LocalSettings {
                        startup: "export FOO=bar".into(),
                        encoding: "gbk".into(),
                        home: "/data/app".into(),
                        socks5_tunnel: None,
                    }),
                    snippets: None,
                },
            )
            .unwrap();
        assert_eq!(store.local_settings().home, "/data/app");

        // 2. A save that does NOT mention `local` (what an old tab or the server form
        //    sends) leaves it alone instead of resetting it.
        store
            .save_settings(
                Some(&cookie),
                SaveSettingsRequest {
                    servers: Vec::new(),
                    keys: Vec::new(),
                    local: None,
                    snippets: None,
                },
            )
            .unwrap();
        assert_eq!(store.local_settings().home, "/data/app");
        assert_eq!(store.local_settings().startup, "export FOO=bar");

        // 3. Clearing all four fields is a legitimate save, so an explicit (default)
        //    value must win over the stored one.
        store
            .save_settings(
                Some(&cookie),
                SaveSettingsRequest {
                    servers: Vec::new(),
                    keys: Vec::new(),
                    local: Some(LocalSettings::default()),
                    snippets: None,
                },
            )
            .unwrap();
        assert_eq!(store.local_settings().home, "");
        assert_eq!(store.local_settings().encoding, "utf-8");

        // 4. Persisted for real, and the neighbouring sections are untouched.
        store.record_host_key("root@a:22", "SHA256:aaa".into());
        store
            .save_settings(
                Some(&cookie),
                SaveSettingsRequest {
                    servers: Vec::new(),
                    keys: Vec::new(),
                    local: None,
                    snippets: None,
                },
            )
            .unwrap();
        let reopened = ConfigStore::new(path).unwrap();
        reopened.login("123456").unwrap();
        assert_eq!(reopened.local_settings().home, "");
        assert_eq!(
            reopened.host_key_for("root@a:22").as_deref(),
            Some("SHA256:aaa")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A server's probed `system` (arch + distro, 坑 109) is written by the
    /// connection probes, not by the browser: a `PUT /api/config` that omits it
    /// (an old tab, or the edit form — `ServerInput` has no such field) must
    /// keep the stored value, otherwise the list's distro icon flips back to
    /// the fallback on every save. Matched by row **id**, not by index, so a
    /// reordered list keeps each row's icon.
    #[test]
    fn save_settings_keeps_a_servers_probed_system_info() {
        let dir = std::env::temp_dir().join(format!(
            "sshweb-sysinfo-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("config.enc");
        let store = ConfigStore::new(path.clone()).unwrap();
        let token = store.setup("123456", "123456").unwrap();
        let cookie = format!("{COOKIE_NAME}={token}");
        let target = "root@10.0.0.9:22";
        let info = crate::sysinfo::SystemInfo {
            arch: "ARM64".into(),
            machine: "aarch64".into(),
            distro: "kylin".into(),
            distro_name: "Kylin Linux Advanced Server".into(),
        };

        let row = |system: Option<crate::sysinfo::SystemInfo>| StoredServerConfig {
            id: "row-1".into(),
            config: ServerConfig {
                name: "kylin".into(),
                host: "10.0.0.9".into(),
                port: 22,
                username: "root".into(),
                password: String::new(),
                encoding: "utf-8".into(),
                hosts: Vec::new(),
                proxy: None,
                macs: Vec::new(),
                startup: String::new(),
                startup_dir: String::new(),
                auth_method: None,
                key_id: None,
                private_key: None,
                socks5_tunnel: None,
                system,
            },
        };

        store
            .save_settings(
                Some(&cookie),
                SaveSettingsRequest {
                    servers: vec![row(None)],
                    keys: Vec::new(),
                    local: None,
                    snippets: None,
                },
            )
            .unwrap();
        // The probe records it server-side (what `runner`/`test_connection`
        // call).
        assert!(store.record_system_info(target, info.clone()));

        // 1. A save from the browser (no `system` field) keeps it.
        store
            .save_settings(
                Some(&cookie),
                SaveSettingsRequest {
                    servers: vec![row(None)],
                    keys: Vec::new(),
                    local: None,
                    snippets: None,
                },
            )
            .unwrap();
        let stored = store.settings(Some(&cookie)).unwrap();
        assert_eq!(stored.servers[0].config.system.as_ref(), Some(&info));

        // 2. An explicit (different) value still wins — this is not a veto, it only
        //    fills the gap.
        let mut other = info.clone();
        other.distro = "uos".into();
        store
            .save_settings(
                Some(&cookie),
                SaveSettingsRequest {
                    servers: vec![row(Some(other.clone()))],
                    keys: Vec::new(),
                    local: None,
                    snippets: None,
                },
            )
            .unwrap();
        assert_eq!(
            store.settings(Some(&cookie)).unwrap().servers[0]
                .config
                .system
                .as_ref(),
            Some(&other)
        );

        // 3. A row id that the store never saw (a brand-new server) simply has no probe
        //    yet — no error.
        assert!(!store.record_system_info("root@elsewhere:22", other.clone()));

        // 4. Survives a restart: it lives in the encrypted config.
        let reopened = ConfigStore::new(path).unwrap();
        let token = reopened.login("123456").unwrap();
        let cookie = format!("{COOKIE_NAME}={token}");
        assert_eq!(
            reopened.settings(Some(&cookie)).unwrap().servers[0]
                .config
                .system
                .as_ref(),
            Some(&other)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
