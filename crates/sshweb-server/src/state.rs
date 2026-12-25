//! Shared stateful components of the server.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use dashmap::DashMap;
use parking_lot::Mutex;
use tokio::sync::Notify;

use crate::audit::AuditLog;
use crate::config::ConfigStore;
use crate::forward::ForwardRegistry;
use crate::proxy::ProxyRegistry;
use crate::session::Session;
use crate::stats::SystemStats;
use crate::web::ratelimit::RateLimiter;
use crate::ServerOptions;

/// Default time a session with no attached clients is kept alive before its
/// terminal processes are reaped.
pub const SESSION_RECLAIM_SECS: u64 = 1800;

/// Hard ceiling on **live** sessions.
///
/// The session key is nothing but the name in the WS path
/// (`/api/s/<name>`), so any authenticated client can create another session
/// just by connecting to a fresh name — and every new session immediately
/// spawns an initial shell. Reclamation only looks at the idle TTL (default
/// [`SESSION_RECLAIM_SECS`]) **and** requires zero attached clients, so without
/// a cap a client (or a reconnect loop that generates a new name every time)
/// can pin arbitrarily many PTY/SSH processes for half an hour at a time.
///
/// This is an anti-abuse ceiling, not a quota: a browser keeps one session per
/// tab and reattaches to it on refresh, so 64 is far above normal use.
/// Existing sessions are **never** refused — a refresh to a known name must
/// keep working even when the table is full.
pub const MAX_SESSIONS: usize = 64;

/// Hard cap on registered container HTTP reverse-proxy routes.
pub const MAX_CONTAINER_PROXIES: usize = 64;

/// Target backend for a container HTTP reverse-proxy route
/// (`/api/proxy/{token}`).
///
/// Remote SSH targets share a single pooled [`russh::client::Handle`] so a
/// container page's 30+ parallel asset requests multiplex over one SSH
/// connection instead of triggering an SSH handshake storm / hitting sshd
/// `MaxStartups`.
#[derive(Clone)]
pub struct ContainerProxyTarget {
    pub server: Option<crate::web::protocol::ServerConfig>,
    pub host: String,
    pub port: u16,
    #[allow(dead_code)]
    pub label: String,
    pub ssh_handle:
        Arc<tokio::sync::Mutex<Option<Arc<russh::client::Handle<crate::ssh::SshHandler>>>>>,
}

/// Shared state object for global server logic.
pub struct ServerState {
    /// Command used to launch shells in new sessions.
    shell_command: String,

    /// All currently active sessions, keyed by session name.
    store: DashMap<String, Arc<Session>>,

    /// System statistics (CPU, memory, time) for the stats endpoint.
    stats: SystemStats,

    /// Encrypted server-side settings and access-control state.
    config: Arc<ConfigStore>,

    /// Idle sessions are reclaimed after this long without any client.
    session_ttl: Duration,

    /// Serializes "count the table, then insert a new session".
    ///
    /// `DashMap::len` read-locks **every** shard, so it cannot run while an
    /// `entry` guard holds one of those shard locks (the same thread would
    /// deadlock on itself — `parking_lot` locks are not reentrant). A separate
    /// mutex keeps the capacity check and the insert in one step for all
    /// creators: with the two-step form two clients racing on two *different*
    /// fresh names both read `MAX_SESSIONS - 1` and the table ends up one over
    /// the cap (the same "check and insert must share one critical section"
    /// rule as the per-session shell cap, 已知坑 65). Lock order is
    /// gate → shard; `reclaim_idle` only takes shard locks.
    create_gate: Mutex<()>,

    /// SOCKS5 隧道注册表(每台服务器一个入站代理端口)。
    proxies: ProxyRegistry,

    /// SSH 固定端口转发注册表(`-L` 本地转发 / `-R` 远程转发)。
    forwards: ForwardRegistry,

    /// 操作审计日志(内存环形缓冲 + JSONL 文件)。
    audit: Arc<AuditLog>,

    /// 登录/改密端点按来源 IP 的失败限流(安全审查 M1)。
    auth_limiter: RateLimiter,

    /// Single-flight guard preventing concurrent binary upgrades.
    upgrade_busy: AtomicBool,

    /// Pending in-place restart target once an upgraded binary has replaced the
    /// live executable on disk.
    restart_request: Mutex<Option<RestartRequest>>,

    /// Wakes the main server loop when an in-place restart is requested.
    restart_notify: Notify,

    /// In-memory container HTTP reverse-proxy route table (`token -> target`).
    container_proxies: DashMap<String, ContainerProxyTarget>,
}

/// Target executable and optional backup path handed back to `main` when an
/// online upgrade requests an in-place `execv` restart.
#[derive(Debug, Clone)]
pub struct RestartRequest {
    /// Path to the newly installed executable to `execv`.
    pub exe_path: PathBuf,
    /// Optional backup of the previous executable for rollback if `execv`
    /// fails.
    pub backup_path: Option<PathBuf>,
}

/// RAII guard for the per-server single-flight upgrade lock.
pub(crate) struct UpgradeGuard<'a> {
    flag: &'a AtomicBool,
    latched: bool,
}

impl UpgradeGuard<'_> {
    /// Keep the lock held until the process restarts so no second upgrade can
    /// start during the short response-flush delay.
    pub(crate) fn keep_latched(&mut self) {
        self.latched = true;
    }
}

impl Drop for UpgradeGuard<'_> {
    fn drop(&mut self) {
        if !self.latched {
            self.flag.store(false, Ordering::Release);
        }
    }
}

/// The shell used for new local terminals when `--shell` is not given: prefer
/// the launching environment's `$SHELL` (so `sshweb -d` inherits the deploy
/// user's login shell, e.g. bash), falling back to `/bin/bash`. The previous
/// hard-coded `/bin/sh` produced a bare `sh` prompt on deployments that didn't
/// pass `--shell /bin/bash`.
fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/bash".to_string())
}

impl ServerState {
    /// Create an empty server state.
    pub fn new(options: ServerOptions) -> Result<Self> {
        let shell_command = options.shell.unwrap_or_else(default_shell);
        let config_path = options
            .config_path
            .unwrap_or_else(ConfigStore::default_path);
        let audit = Arc::new(AuditLog::for_config_path(&config_path));
        let config = ConfigStore::new(config_path)?;
        Ok(Self {
            shell_command,
            store: DashMap::new(),
            stats: SystemStats::new(),
            config: Arc::clone(&config),
            session_ttl: Duration::from_secs(options.session_ttl.unwrap_or(SESSION_RECLAIM_SECS)),
            create_gate: Mutex::new(()),
            proxies: ProxyRegistry::new(Some(Arc::clone(&config))),
            forwards: ForwardRegistry::new(config),
            audit,
            auth_limiter: RateLimiter::default(),
            upgrade_busy: AtomicBool::new(false),
            restart_request: Mutex::new(None),
            restart_notify: Notify::new(),
            container_proxies: DashMap::new(),
        })
    }

    /// Returns the shell command used for new sessions.
    pub fn shell_command(&self) -> String {
        self.shell_command.clone()
    }

    /// Returns the system statistics tracker.
    pub fn stats(&self) -> &SystemStats {
        &self.stats
    }

    /// Returns the encrypted configuration store.
    pub fn config(&self) -> Arc<ConfigStore> {
        Arc::clone(&self.config)
    }

    /// Returns the SOCKS5 tunnel registry.
    pub fn proxies(&self) -> &ProxyRegistry {
        &self.proxies
    }

    /// Returns the SSH fixed port forward registry (`-L` / `-R`).
    pub fn forwards(&self) -> &ForwardRegistry {
        &self.forwards
    }

    /// Returns the operation audit logger.
    pub fn audit(&self) -> &Arc<AuditLog> {
        &self.audit
    }

    /// Register (or reuse) a container HTTP reverse-proxy target and return its
    /// path token. Evicts the first entry when full to stay bounded.
    pub fn register_container_proxy(&self, target: ContainerProxyTarget) -> String {
        let host_key = target
            .server
            .as_ref()
            .map(|s| s.target_key())
            .unwrap_or_else(|| "local".to_string());
        for entry in self.container_proxies.iter() {
            let v = entry.value();
            let existing_key = v
                .server
                .as_ref()
                .map(|s| s.target_key())
                .unwrap_or_else(|| "local".to_string());
            if existing_key == host_key && v.port == target.port {
                return entry.key().clone();
            }
        }
        if self.container_proxies.len() >= MAX_CONTAINER_PROXIES {
            if let Some(first) = self
                .container_proxies
                .iter()
                .next()
                .map(|e| e.key().clone())
            {
                self.container_proxies.remove(&first);
            }
        }
        let token = sshweb_core::rand_alphanumeric(12).to_lowercase();
        self.container_proxies.insert(token.clone(), target);
        token
    }

    /// Look up a registered container HTTP reverse-proxy target by token.
    pub fn get_container_proxy(&self, token: &str) -> Option<ContainerProxyTarget> {
        self.container_proxies.get(token).map(|e| e.value().clone())
    }

    /// Snapshot of all live terminal sessions for the Settings session manager.
    pub fn list_terminal_sessions(&self) -> Vec<TerminalSessionInfo> {
        let mut out: Vec<TerminalSessionInfo> = self
            .store
            .iter()
            .map(|entry| {
                let s = entry.value();
                let shells = s
                    .visible_shell_summary()
                    .into_iter()
                    .map(|(sid, target)| TerminalShellInfo { sid, target })
                    .collect();
                TerminalSessionInfo {
                    name: s.name().to_string(),
                    clients: s.client_count(),
                    shells,
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Force-terminate and remove a live terminal session by name.
    pub fn kill_terminal_session(&self, name: &str) -> bool {
        if let Some((_, session)) = self.store.remove(name) {
            session.shutdown();
            true
        } else {
            false
        }
    }

    /// Returns the auth-failure rate limiter (login / change-password).
    pub fn auth_limiter(&self) -> &RateLimiter {
        &self.auth_limiter
    }

    /// Acquire the single-flight lock for an in-place binary upgrade.
    pub(crate) fn try_begin_upgrade(&self) -> Option<UpgradeGuard<'_>> {
        self.upgrade_busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| UpgradeGuard {
                flag: &self.upgrade_busy,
                latched: false,
            })
    }

    /// Record a pending in-place restart and wake the server's signal task.
    pub(crate) fn request_restart(&self, req: RestartRequest) {
        *self.restart_request.lock() = Some(req);
        self.restart_notify.notify_waiters();
    }

    /// Resolve once an online upgrade asks the server to shut down and re-exec.
    pub(crate) async fn wait_restart(&self) -> RestartRequest {
        loop {
            // Register the waiter BEFORE checking the slot so a concurrent
            // `request_restart` cannot slip between the check and the await.
            let notified = self.restart_notify.notified();
            if let Some(req) = self.restart_request.lock().clone() {
                return req;
            }
            notified.await;
        }
    }

    /// Look up an active session by name.
    pub fn get(&self, name: &str) -> Option<Arc<Session>> {
        self.store.get(name).map(|e| Arc::clone(e.value()))
    }

    /// Atomically fetch the session `name`, or create it via `init` and store
    /// it — unless the table already holds [`MAX_SESSIONS`] sessions, in which
    /// case a **new** one is refused with [`SessionLimitReached`].
    ///
    /// Concurrent connections for the same key share one session (a refresh's
    /// overlapping connection never creates a duplicate or kills the live
    /// one). An **existing** session is never refused, so the cap can never
    /// lock a user out of the terminals they already have open: the ceiling
    /// only bounds how many *extra* session names a client may mint.
    ///
    /// The capacity check and the insert share `create_gate`, so two clients
    /// racing on two different fresh names cannot both squeeze past the last
    /// free slot. `DashMap::len` read-locks every shard, so it must run
    /// *before* an entry guard exists — hence the gate, not a check inside the
    /// `Vacant` arm.
    pub fn get_or_try_create(
        &self,
        name: &str,
        init: impl FnOnce() -> Arc<Session>,
    ) -> std::result::Result<Arc<Session>, SessionLimitReached> {
        use dashmap::mapref::entry::Entry;

        // Fast path (no gate): resumes/refreshes of a known session, the common
        // case, and they bypass the cap by design.
        if let Some(session) = self.get(name) {
            return Ok(session);
        }

        let _gate = self.create_gate.lock();
        // Re-check under the gate: another creator may have inserted this very
        // name (or filled the table) while we waited for it.
        if let Some(session) = self.get(name) {
            return Ok(session);
        }
        if self.store.len() >= MAX_SESSIONS {
            return Err(SessionLimitReached);
        }
        Ok(match self.store.entry(name.to_string()) {
            Entry::Occupied(entry) => entry.get().clone(),
            Entry::Vacant(entry) => {
                let session = init();
                entry.insert(Arc::clone(&session));
                session
            }
        })
    }

    /// Reap sessions that have had no attached client for the idle TTL. Runs
    /// on a background sweeper; a session is only ever reclaimed while idle,
    /// so an attached client never sees its session shut down.
    ///
    /// The tenant check and the removal must be one atomic step
    /// (`DashMap::remove_if`): with the two-step form a client attaching to a
    /// name between the scan and the `remove` gets the session back from
    /// `get_or_try_create` and immediately loses it to `shutdown()` —
    /// "connected, then every terminal vanished".
    pub fn reclaim_idle(&self) {
        let ttl = self.session_ttl;
        let now = Instant::now();
        let names: Vec<String> = self.store.iter().map(|e| e.key().clone()).collect();
        for name in names {
            let removed = self
                .store
                .remove_if(&name, |_, session| session_is_idle(session, ttl, now));
            if let Some((_, session)) = removed {
                tracing::info!(name = %session.name(), "reclaiming idle session");
                session.shutdown();
            }
        }
    }

    /// Send a graceful shutdown signal to every session.
    pub fn shutdown(&self) {
        for entry in &self.store {
            entry.value().shutdown();
        }
        // Stop every SOCKS5 tunnel and fixed port forward.
        let proxies = self.proxies.clone();
        let forwards = self.forwards.clone();
        tokio::spawn(async move {
            proxies.shutdown_all().await;
            forwards.shutdown_all().await;
        });
    }
}

/// Summary of one live terminal session (for the Settings session manager).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSessionInfo {
    /// Stable session key (WS `/api/s/<name>`).
    pub name: String,
    /// Number of currently connected browser WebSocket clients.
    pub clients: usize,
    /// Visible terminal tabs inside this session.
    pub shells: Vec<TerminalShellInfo>,
}

/// Summary of one visible shell inside a [`TerminalSessionInfo`].
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalShellInfo {
    /// Shell id (`Sid`).
    pub sid: u32,
    /// Display target (`name (user@host:port)` or local label).
    pub target: String,
}

/// The session table is full: [`MAX_SESSIONS`] live sessions already exist, so
/// a **new** name is refused. An existing name is never rejected (see
/// [`ServerState::get_or_try_create`]); the caller turns this into an HTTP 503
/// before the WebSocket upgrade, so the browser shows a readable message
/// instead of a dropped connection.
#[derive(Debug, Clone, Copy)]
pub struct SessionLimitReached;

impl std::fmt::Display for SessionLimitReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "服务端会话数已达上限（{MAX_SESSIONS}），请关闭不用的浏览器标签页后重试"
        )
    }
}

impl std::error::Error for SessionLimitReached {}

/// Whether a session may be reclaimed now: nobody attached and idle for at
/// least `ttl`. Used inside `DashMap::remove_if`, i.e. under the map's shard
/// lock, so the answer cannot go stale before the removal happens.
fn session_is_idle(session: &Session, ttl: Duration, now: Instant) -> bool {
    session.client_count() == 0
        && session
            .idle_since()
            .is_some_and(|since| now.duration_since(since) >= ttl)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A throwaway state object. No network is touched: `ServerState::new` only
    /// builds the config store (a nonexistent path = empty store), the stats
    /// tracker and the (empty) proxy registry.
    fn test_state() -> ServerState {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sshweb-state-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        ServerState::new(ServerOptions {
            config_path: Some(dir.join("config.enc")),
            ..Default::default()
        })
        .expect("a state object only needs a writable config path")
    }

    /// A session whose initial shell is **not** spawned: the cap is about
    /// session-table entries, and `#[tokio::test]` keeps `Session::new`'s write
    /// worker happy without starting any PTY.
    fn blank_session(name: &str, state: &ServerState) -> Arc<Session> {
        Session::new(name.to_string(), state.shell_command(), state.config())
    }

    /// An authenticated client could otherwise mint sessions without bound
    /// because the only reclamation is the idle TTL. The 65th **new** name is
    /// refused, while every already-existing session stays reachable — a
    /// refresh must never be locked out by the anti-abuse ceiling.
    #[tokio::test]
    async fn new_sessions_are_refused_past_the_cap_but_existing_ones_resume() {
        let state = test_state();
        for i in 0..MAX_SESSIONS {
            let name = format!("s{i}");
            let session = state
                .get_or_try_create(&name, || blank_session(&name, &state))
                .expect("the first MAX_SESSIONS names must be accepted");
            assert_eq!(session.name(), name);
        }
        assert_eq!(state.store.len(), MAX_SESSIONS, "the table is now full");

        // The 65th *new* name is refused...
        let err = match state
            .get_or_try_create("one-too-many", || blank_session("one-too-many", &state))
        {
            Ok(_) => panic!("past MAX_SESSIONS a new session must be refused"),
            Err(err) => err,
        };
        // ...and its text must be user-facing (the HTTP layer turns this into a
        // 503 whose body is shown to the user and logged verbatim).
        let text = err.to_string();
        assert!(text.contains("会话"), "{text}");
        assert!(text.contains(&MAX_SESSIONS.to_string()), "{text}");
        assert!(
            !state.store.contains_key("one-too-many"),
            "a refused creation must not leave an entry behind"
        );

        // ...while an existing name is still resumed, cap or not.
        let first = state
            .get_or_try_create("s0", || panic!("an existing name must not re-create"))
            .expect("an existing session is never refused");
        assert_eq!(first.name(), "s0");
        assert_eq!(state.store.len(), MAX_SESSIONS);

        // Stop the sessions' write workers instead of relying on the test
        // runtime to abort them.
        state.shutdown();
    }

    /// Reclaiming a slot must free exactly one: the ceiling counts live
    /// sessions, not names ever seen.
    #[tokio::test]
    async fn reclaiming_a_session_makes_room_again() {
        // A zero-length TTL makes every session idle immediately, which is the
        // same path the background sweeper takes (the only other difference is
        // the 10 s sweep interval in `Server::listen`).
        let state = ServerState::new(ServerOptions {
            config_path: Some(
                std::env::temp_dir().join(format!("sshweb-state-reclaim-{}", std::process::id())),
            ),
            session_ttl: Some(0),
            ..Default::default()
        })
        .expect("test state");
        for i in 0..MAX_SESSIONS {
            let name = format!("s{i}");
            state
                .get_or_try_create(&name, || blank_session(&name, &state))
                .expect("the first MAX_SESSIONS names must be accepted");
        }
        assert!(state
            .get_or_try_create("rejected", || blank_session("rejected", &state))
            .is_err());

        state.reclaim_idle();
        assert_eq!(state.store.len(), 0, "every idle session is reclaimed");

        state
            .get_or_try_create("after-reclaim", || blank_session("after-reclaim", &state))
            .expect("a freed table accepts a new session again");
    }

    /// The refusal is what the HTTP layer turns into 503, and its text has to
    /// be readable on its own (the browser shows the response body).
    #[test]
    fn session_limit_message_names_the_cap() {
        let text = SessionLimitReached.to_string();
        assert!(
            text.contains(&MAX_SESSIONS.to_string()),
            "the message must name the limit: {text}"
        );
        assert!(
            text.contains("会话"),
            "the message is user-facing Chinese: {text}"
        );
    }
}
