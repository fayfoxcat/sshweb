//! Encrypted, server-side configuration and browser access control.

mod crypto;
#[cfg(test)]
mod tests;
mod types;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
use anyhow::{bail, Context, Result};
use base64::prelude::{Engine as _, BASE64_STANDARD};
use parking_lot::{Mutex, RwLock};
pub use types::{
    AuthSessionInfo, CommandSnippet, DangerGuardConfig, KeyInfo, PublicSettings,
    SaveSettingsRequest, ServerRow, ServerSettings, Status, StoredKey, StoredServerConfig,
};

use self::crypto::{
    constant_time_eq, decode_fixed, derive_key, generate_key, random_array, read_encrypted_file_at,
    EncryptedFile, PersistTarget, Snapshot, Staged, ASSOCIATED_DATA, FILE_VERSION, KEY_BYTES,
    NONCE_BYTES, SALT_BYTES,
};
use self::types::normalize_snippets;
use crate::web::protocol::LocalSettings;

const MIN_PASSWORD_LENGTH: usize = 6;
const COOKIE_NAME: &str = "sshweb_auth";
const STALE_AUTH: &str = "认证状态已失效，请重新登录";
/// Server-side session token lifetime matching the cookie `Max-Age` (30 days).
const SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Hard cap on concurrent in-memory auth sessions to prevent unbounded growth.
const MAX_AUTH_SESSIONS: usize = 1024;

#[derive(Debug, Clone)]
struct Unlocked {
    settings: ServerSettings,
    key: [u8; KEY_BYTES],
    salt: [u8; SALT_BYTES],
}

/// Per-session metadata stored alongside the opaque cookie token.
#[derive(Debug, Clone)]
struct SessionRecord {
    id: String,
    created: Instant,
    created_at: u64,
    ip: String,
    user_agent: String,
}

/// Persistent encrypted configuration store and in-memory authentication state.
pub struct ConfigStore {
    path: PathBuf,
    /// The cached ciphertext. Behind an `Arc` so a background write can refresh
    /// it from its own task (see [`PersistTarget`]).
    encrypted: Arc<Mutex<Option<EncryptedFile>>>,
    unlocked: RwLock<Option<Unlocked>>,
    sessions: Mutex<HashMap<String, SessionRecord>>,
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
            sessions: Mutex::new(HashMap::new()),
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

    /// Check whether a request carries a currently valid (non-expired)
    /// authentication cookie.
    pub fn is_authenticated(&self, cookie_header: Option<&str>) -> bool {
        let Some(token) = cookie_value(cookie_header, COOKIE_NAME) else {
            return false;
        };
        self.is_session_valid(token)
    }

    fn is_session_valid(&self, token: &str) -> bool {
        let mut sessions = self.sessions.lock();
        let Some(rec) = sessions.get(token) else {
            return false;
        };
        if Instant::now().saturating_duration_since(rec.created) >= SESSION_TTL {
            sessions.remove(token);
            self.pending_change.lock().remove(token);
            return false;
        }
        true
    }

    /// Whether TOTP two-factor authentication is enabled (only known once the
    /// encrypted config has been decrypted into memory).
    pub fn totp_enabled(&self) -> bool {
        self.unlocked
            .read()
            .as_ref()
            .is_some_and(|u| u.settings.totp_secret.is_some())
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

    /// Authenticate with the configured access password (and optional TOTP
    /// code when 2FA is enabled). Kept as a thin wrapper for callers/tests
    /// without HTTP peer metadata.
    pub fn login(&self, password: &str) -> Result<String> {
        self.login_with_meta(password, None, String::new(), String::new())
    }

    /// Authenticate with password, optional TOTP code, and client metadata
    /// (source IP + User-Agent) for the active-session manager.
    pub fn login_with_meta(
        &self,
        password: &str,
        totp_code: Option<&str>,
        ip: String,
        user_agent: String,
    ) -> Result<String> {
        if !self.is_setup() {
            // First-boot: the only credential is the one-time setup key printed
            // at startup. Hold the lock across verification + consumption so
            // two concurrent logins cannot both redeem the same key.
            {
                let mut guard = self.setup_key.lock();
                let key = guard
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("安装密钥已失效，请重启服务查看新密钥"))?;
                if !constant_time_eq(password.as_bytes(), key.as_bytes()) {
                    bail!("安装密钥错误");
                }
                *guard = None;
            }
            let token = self.create_session_with_meta(ip, user_agent);
            self.pending_change.lock().insert(token.clone());
            return Ok(token);
        }
        let (salt, key, settings) = self.decrypt_with_key(password)?;
        if let Some(secret) = settings.totp_secret.as_deref() {
            let code = totp_code.unwrap_or("").trim();
            if code.is_empty() {
                bail!("TOTP_REQUIRED");
            }
            if !crate::totp::verify_now(secret, code)? {
                bail!("二次验证动态口令错误");
            }
        }
        *self.unlocked.write() = Some(Unlocked {
            settings,
            key,
            salt,
        });
        Ok(self.create_session_with_meta(ip, user_agent))
    }

    /// Enable TOTP 2FA for an authenticated session after verifying `code`
    /// against `secret`.
    pub fn enable_totp(&self, cookie_header: Option<&str>, secret: &str, code: &str) -> Result<()> {
        let secret = secret.trim().to_ascii_uppercase();
        if !crate::totp::verify_now(&secret, code)? {
            bail!("动态口令校验失败，请确认设备时间准确后重试");
        }
        self.with_state_mut(cookie_header, |state| {
            state.settings.totp_secret = Some(secret);
            Ok(((), true))
        })
    }

    /// Disable TOTP 2FA after re-verifying the current access password.
    pub fn disable_totp(&self, cookie_header: Option<&str>, password: &str) -> Result<()> {
        self.verify_current_password(cookie_header, password)?;
        self.with_state_mut(cookie_header, |state| {
            let changed = state.settings.totp_secret.take().is_some();
            Ok(((), changed))
        })
    }

    /// Verify `password` against the currently unlocked encryption key outside
    /// the write lock (used by TOTP disable and Web encrypted backup export).
    fn verify_current_password(&self, cookie_header: Option<&str>, password: &str) -> Result<()> {
        self.require_auth(cookie_header)?;
        let (salt, key) = {
            let guard = self.unlocked.read();
            let state = guard.as_ref().ok_or_else(|| anyhow::anyhow!(STALE_AUTH))?;
            (state.salt, state.key)
        };
        let derived = derive_key(password, &salt)?;
        if !constant_time_eq(&derived, &key) {
            bail!("当前访问密码错误");
        }
        Ok(())
    }

    /// List all currently valid browser login sessions (newest first).
    pub fn list_auth_sessions(&self, cookie_header: Option<&str>) -> Result<Vec<AuthSessionInfo>> {
        self.require_auth(cookie_header)?;
        let current_token = cookie_value(cookie_header, COOKIE_NAME).unwrap_or("");
        let now = Instant::now();
        let mut sessions = self.sessions.lock();
        sessions.retain(|t, rec| {
            let alive = now.saturating_duration_since(rec.created) < SESSION_TTL;
            if !alive {
                self.pending_change.lock().remove(t);
            }
            alive
        });
        let mut list: Vec<AuthSessionInfo> = sessions
            .iter()
            .map(|(token, rec)| AuthSessionInfo {
                id: rec.id.clone(),
                created_at: rec.created_at,
                ip: rec.ip.clone(),
                user_agent: rec.user_agent.clone(),
                current: token == current_token,
            })
            .collect();
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(list)
    }

    /// Revoke a specific login session by its opaque `id`.
    pub fn revoke_auth_session(&self, cookie_header: Option<&str>, id: &str) -> Result<bool> {
        self.require_auth(cookie_header)?;
        let mut sessions = self.sessions.lock();
        let target = sessions
            .iter()
            .find(|(_, rec)| rec.id == id)
            .map(|(token, _)| token.clone());
        let Some(token) = target else {
            return Ok(false);
        };
        sessions.remove(&token);
        self.pending_change.lock().remove(&token);
        let empty = sessions.is_empty();
        drop(sessions);
        if empty {
            *self.unlocked.write() = None;
        }
        Ok(true)
    }

    /// Authenticated web export of the encrypted `config.enc` bytes after
    /// re-verifying the current access password.
    pub fn export_backup_authed(
        &self,
        cookie_header: Option<&str>,
        password: &str,
    ) -> Result<Vec<u8>> {
        self.verify_current_password(cookie_header, password)?;
        self.export_backup()
    }

    /// Authenticated web import of an encrypted `config.enc` backup: verifies
    /// the backup can be decrypted with `backup_password`, replaces the file
    /// atomically, and updates the live unlocked state in place so the session
    /// stays usable without kicking the user out.
    pub fn import_backup_authed(
        &self,
        cookie_header: Option<&str>,
        backup_password: &str,
        bytes: &[u8],
    ) -> Result<ServerSettings> {
        self.require_auth(cookie_header)?;
        let file: EncryptedFile =
            serde_json::from_slice(bytes).context("备份文件不是有效的加密配置文件")?;
        if file.version != FILE_VERSION {
            bail!("不支持的配置版本 {}", file.version);
        }
        let salt = decode_fixed::<SALT_BYTES>(&file.salt)?;
        let nonce = decode_fixed::<NONCE_BYTES>(&file.nonce)?;
        let key = derive_key(backup_password, &salt)?;
        let ciphertext = BASE64_STANDARD
            .decode(&file.ciphertext)
            .context("备份文件密文损坏")?;
        let cipher = Aes256Gcm::new_from_slice(&key).expect("AES-256 key has fixed size");
        let plaintext = cipher
            .decrypt(
                &Nonce::from(nonce),
                aes_gcm::aead::Payload {
                    msg: &ciphertext,
                    aad: ASSOCIATED_DATA,
                },
            )
            .map_err(|_| anyhow::anyhow!("备份文件解密失败：备份密码错误"))?;
        let settings: ServerSettings =
            serde_json::from_slice(&plaintext).context("备份文件内容无效")?;
        self.persist_target().replace_file(file, bytes)?;
        *self.unlocked.write() = Some(Unlocked {
            settings: settings.clone(),
            key,
            salt,
        });
        Ok(settings)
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
                &Nonce::from(nonce),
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
        if !self.is_session_valid(token) {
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

        // Stage the write (encrypting the current settings with the new key)
        // and commit the new key under the same lock, so a concurrent save
        // cannot stage a snapshot of the *old* key behind this one (it would
        // then be the file's last writer while the process verified with the
        // new key). The config lock is therefore held across this one write — a
        // password change is a rare, explicit action, and readers waiting
        // through a single write is the price of that ordering.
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
        self.sessions.lock().retain(|t, _| *t == token);
        self.pending_change.lock().retain(|t| *t == token);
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
        self.sessions.lock().retain(|t, _| t == token);
        Ok(())
    }

    /// Revoke a session token.
    pub fn logout(&self, cookie_header: Option<&str>) {
        if let Some(token) = cookie_value(cookie_header, COOKIE_NAME) {
            self.sessions.lock().remove(token);
            self.pending_change.lock().remove(token);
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

    /// Return the saved `startup_dir` for `target` (`user@host:port`) when the
    /// unlocked server list contains **exactly one** entry matching that
    /// target. Returns `None` when locked, absent, or ambiguous (multiple
    /// saved rows sharing the same `user@host:port` with potentially different
    /// startup dirs).
    pub fn unique_server_startup_dir_for(&self, target: &str) -> Option<String> {
        let guard = self.unlocked.read();
        let state = guard.as_ref()?;
        let mut matches = state
            .settings
            .servers
            .iter()
            .filter(|s| s.config.target_key() == target);
        let first = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(first.config.startup_dir.clone())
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
            // SSH keys are managed exclusively via `/api/keys`; never let
            // `PUT /api/config` overwrite `state.settings.keys`.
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
            // `keys` 的"非空才合并"——全部清空是合法操作,拿默认值当"没提到"
            // 会把清空操作吃掉,所以请求体里用 `Option` 明确区分两者(`None` =
            // 不改)。
            if let Some(mut local) = settings.local {
                local.name = local.name.trim().chars().take(128).collect();
                state.settings.local = local;
            }
            // 命令片段:与 `local` 同样的 `Option` 语义(删除最后一条 =
            // 显式空列表)。
            if let Some(snippets) = settings.snippets {
                state.settings.snippets = normalize_snippets(snippets)?;
            }
            if let Some(mut danger) = settings.danger_guard {
                danger.patterns = danger
                    .patterns
                    .into_iter()
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .take(100)
                    .collect();
                state.settings.danger_guard = danger;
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

    #[cfg(test)]
    fn create_session(&self) -> String {
        self.create_session_with_meta(String::new(), String::new())
    }

    fn create_session_with_meta(&self, ip: String, user_agent: String) -> String {
        let bytes = random_array::<32>();
        let token = BASE64_STANDARD.encode(bytes);
        let now = Instant::now();
        let created_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let ua: String = user_agent.chars().take(120).collect();
        let rec = SessionRecord {
            id: sshweb_core::rand_alphanumeric(12),
            created: now,
            created_at,
            ip,
            user_agent: ua,
        };
        let mut sessions = self.sessions.lock();
        sessions.retain(|t, r| {
            let alive = now.saturating_duration_since(r.created) < SESSION_TTL;
            if !alive {
                self.pending_change.lock().remove(t);
            }
            alive
        });
        while sessions.len() >= MAX_AUTH_SESSIONS {
            let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, r)| r.created)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            sessions.remove(&oldest);
            self.pending_change.lock().remove(&oldest);
        }
        sessions.insert(token.clone(), rec);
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
                &Nonce::from(nonce),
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

fn validate_password(password: &str, confirmation: &str) -> Result<()> {
    if password.chars().count() < MIN_PASSWORD_LENGTH {
        bail!("访问密码至少需要 {MIN_PASSWORD_LENGTH} 个字符");
    }
    if password != confirmation {
        bail!("两次输入的访问密码不一致");
    }
    Ok(())
}

/// Extract a single cookie value by name from a `Cookie` header.
pub(crate) fn cookie_value<'a>(header: Option<&'a str>, name: &str) -> Option<&'a str> {
    header?.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        (key == name).then_some(value)
    })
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
