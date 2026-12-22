//! SSH fixed port forwarding (`-L` local-to-remote and `-R` remote-to-local).
//!
//! Local forwards (`-L`) always bind `127.0.0.1` only (same loopback security
//! floor as SOCKS5 tunnels, 已知坑 83).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use parking_lot::Mutex as SyncMutex;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::config::ConfigStore;
use crate::ssh;
use crate::utils::Shutdown;
use crate::web::protocol::ServerConfig;

/// Maximum number of concurrent active port forward rules per sshweb instance.
const MAX_FORWARDS: usize = 64;
/// Maximum concurrent forwarded TCP connections per rule.
const MAX_CONNS_PER_FORWARD: usize = 128;
/// SSH connect timeout shared with SFTP / SOCKS5 paths.
const CONNECT_TIMEOUT: Duration = crate::ssh::SSH_CONNECT_TIMEOUT;

/// Direction of an SSH port forward rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForwardKind {
    /// Local forward (`-L`): listens on `127.0.0.1:local_port` and forwards to
    /// `remote_host:remote_port` via the SSH server.
    Local,
    /// Remote forward (`-R`): asks the SSH server to listen on
    /// `remote_host:remote_port` and forwards incoming connections to
    /// `local_host:local_port` on this machine.
    Remote,
}

/// Request payload to create an SSH port forward rule.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateForwardRequest {
    /// Saved server id (`StoredServerConfig::id`).
    pub server_id: String,
    /// `"local"` (`-L`) or `"remote"` (`-R`).
    pub kind: ForwardKind,
    /// Local bind/target host (for `-L` forced to `127.0.0.1`; for `-R`
    /// defaults to `127.0.0.1`).
    #[serde(default)]
    pub local_host: String,
    /// Local port (0 = auto-assign for `-L`; required > 0 for `-R`).
    pub local_port: u16,
    /// Remote target/bind host (defaults to `127.0.0.1`).
    #[serde(default)]
    pub remote_host: String,
    /// Remote port (required > 0).
    pub remote_port: u16,
}

/// Public summary of one active port forward rule.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardStatus {
    /// Unique identifier for stopping this rule.
    pub id: String,
    /// Server id (`StoredServerConfig::id`).
    pub server_id: String,
    /// Human-readable server display name.
    pub server_name: String,
    /// `user@host:port` target key.
    pub server_key: String,
    /// `"local"` (`-L`) or `"remote"` (`-R`).
    pub kind: ForwardKind,
    /// Local bind/target host.
    pub local_host: String,
    /// Effective local port.
    pub local_port: u16,
    /// Remote target/bind host.
    pub remote_host: String,
    /// Effective remote port.
    pub remote_port: u16,
}

struct ActiveForward {
    status: ForwardStatus,
    shutdown: Shutdown,
    /// Kept alive for `-R` rules so the SSH session stays open until stopped.
    remote_handle: Option<Arc<russh::client::Handle<ssh::SshHandler>>>,
}

/// Global registry of active `-L` / `-R` SSH port forwards.
#[derive(Clone)]
pub struct ForwardRegistry {
    inner: Arc<Mutex<HashMap<String, Arc<ActiveForward>>>>,
    config: Arc<ConfigStore>,
}

impl ForwardRegistry {
    /// Create an empty port-forward registry.
    pub fn new(config: Arc<ConfigStore>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            config,
        }
    }

    /// List all currently active port forwards.
    pub async fn list(&self) -> Vec<ForwardStatus> {
        let guard = self.inner.lock().await;
        let mut out: Vec<ForwardStatus> = guard.values().map(|f| f.status.clone()).collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Start a new `-L` or `-R` forward rule on `server`.
    pub async fn start(
        &self,
        server_id: String,
        server: ServerConfig,
        req: CreateForwardRequest,
    ) -> Result<ForwardStatus> {
        if req.remote_port == 0 {
            bail!("远端端口必须大于 0");
        }
        {
            let guard = self.inner.lock().await;
            if guard.len() >= MAX_FORWARDS {
                bail!("端口转发规则数量已达上限（{MAX_FORWARDS}）");
            }
        }
        let remote_host = if req.remote_host.trim().is_empty() {
            "127.0.0.1".to_string()
        } else {
            req.remote_host.trim().to_string()
        };

        match req.kind {
            ForwardKind::Local => {
                self.start_local(
                    server_id,
                    server,
                    req.local_port,
                    remote_host,
                    req.remote_port,
                )
                .await
            }
            ForwardKind::Remote => {
                if req.local_port == 0 {
                    bail!("远程转发（-R）必须指定本地目标端口");
                }
                let local_host = if req.local_host.trim().is_empty() {
                    "127.0.0.1".to_string()
                } else {
                    req.local_host.trim().to_string()
                };
                self.start_remote(
                    server_id,
                    server,
                    local_host,
                    req.local_port,
                    remote_host,
                    req.remote_port,
                )
                .await
            }
        }
    }

    async fn start_local(
        &self,
        server_id: String,
        server: ServerConfig,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<ForwardStatus> {
        // Connect first so bad auth / host-key mismatch fails cleanly before
        // binding.
        let handle = Arc::new(
            tokio::time::timeout(CONNECT_TIMEOUT, ssh::connect(&server, Some(&self.config)))
                .await
                .map_err(|_| anyhow::anyhow!("SSH 连接超时({CONNECT_TIMEOUT:?})"))??,
        );
        // Loopback only (已知坑 83).
        let listener = TcpListener::bind(("127.0.0.1", local_port))
            .await
            .with_context(|| format!("无法监听 127.0.0.1:{local_port}（端口可能已被占用）"))?;
        let bound_port = listener.local_addr()?.port();

        let id = sshweb_core::rand_alphanumeric(10);
        let status = ForwardStatus {
            id: id.clone(),
            server_id,
            server_name: server.name.clone(),
            server_key: server.target_key(),
            kind: ForwardKind::Local,
            local_host: "127.0.0.1".to_string(),
            local_port: bound_port,
            remote_host: remote_host.clone(),
            remote_port,
        };
        let shutdown = Shutdown::new();
        let active = Arc::new(ActiveForward {
            status: status.clone(),
            shutdown: shutdown.clone(),
            remote_handle: None,
        });

        {
            let mut guard = self.inner.lock().await;
            if guard.len() >= MAX_FORWARDS {
                bail!("端口转发规则数量已达上限（{MAX_FORWARDS}）");
            }
            guard.insert(id.clone(), Arc::clone(&active));
        }

        let ssh_slot = Arc::new(Mutex::new(Some(handle)));
        let config = Arc::clone(&self.config);
        let registry = Arc::clone(&self.inner);
        let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONNS_PER_FORWARD));

        tokio::spawn(async move {
            let stop = shutdown.wait();
            tokio::pin!(stop);
            loop {
                tokio::select! {
                    _ = &mut stop => break,
                    accepted = listener.accept() => {
                        let Ok((mut tcp, peer)) = accepted else {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        };
                        let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                            continue;
                        };
                        let _ = tcp.set_nodelay(true);
                        let ssh_slot = Arc::clone(&ssh_slot);
                        let server = server.clone();
                        let config = Arc::clone(&config);
                        let remote_host = remote_host.clone();
                        let conn_stop = shutdown.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let handle = match get_or_reconnect(&ssh_slot, &server, &config).await {
                                Ok(h) => h,
                                Err(err) => {
                                    warn!(?err, "local port forward SSH reconnect failed");
                                    return;
                                }
                            };
                            let open = handle
                                .channel_open_direct_tcpip(
                                    remote_host.clone(),
                                    u32::from(remote_port),
                                    peer.ip().to_string(),
                                    u32::from(peer.port()),
                                )
                                .await;
                            let channel = match open {
                                Ok(ch) => ch,
                                Err(err) => {
                                    debug!(?err, "direct-tcpip failed, invalidating cached SSH handle");
                                    *ssh_slot.lock().await = None;
                                    return;
                                }
                            };
                            let mut stream = channel.into_stream();
                            tokio::select! {
                                _ = conn_stop.wait() => {}
                                _ = tokio::io::copy_bidirectional(&mut tcp, &mut stream) => {}
                            }
                        });
                    }
                }
            }
            registry.lock().await.remove(&id);
        });

        Ok(status)
    }

    async fn start_remote(
        &self,
        server_id: String,
        server: ServerConfig,
        local_host: String,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<ForwardStatus> {
        let forwards_map = Arc::new(SyncMutex::new(HashMap::new()));
        forwards_map
            .lock()
            .insert(u32::from(remote_port), (local_host.clone(), local_port));

        let handle = tokio::time::timeout(
            CONNECT_TIMEOUT,
            ssh::connect_with_forwards(&server, Some(&self.config), Arc::clone(&forwards_map)),
        )
        .await
        .map_err(|_| anyhow::anyhow!("SSH 连接超时({CONNECT_TIMEOUT:?})"))??;

        let bound_port = handle
            .tcpip_forward(remote_host.clone(), u32::from(remote_port))
            .await
            .map_err(|e| {
                anyhow::anyhow!("远端端口转发失败（请检查 sshd AllowTcpForwarding）：{e}")
            })?;
        let actual_remote_port = if bound_port > 0 {
            bound_port as u16
        } else {
            remote_port
        };
        if u32::from(actual_remote_port) != u32::from(remote_port) {
            forwards_map.lock().insert(
                u32::from(actual_remote_port),
                (local_host.clone(), local_port),
            );
        }

        let id = sshweb_core::rand_alphanumeric(10);
        let status = ForwardStatus {
            id: id.clone(),
            server_id,
            server_name: server.name.clone(),
            server_key: server.target_key(),
            kind: ForwardKind::Remote,
            local_host,
            local_port,
            remote_host,
            remote_port: actual_remote_port,
        };
        let shutdown = Shutdown::new();
        let active = Arc::new(ActiveForward {
            status: status.clone(),
            shutdown,
            remote_handle: Some(Arc::new(handle)),
        });

        let mut guard = self.inner.lock().await;
        if guard.len() >= MAX_FORWARDS {
            bail!("端口转发规则数量已达上限（{MAX_FORWARDS}）");
        }
        guard.insert(id, active);
        Ok(status)
    }

    /// Stop an active forward rule by `id`.
    pub async fn stop(&self, id: &str) -> bool {
        let removed = self.inner.lock().await.remove(id);
        let Some(active) = removed else {
            return false;
        };
        active.shutdown.shutdown();
        if let Some(handle) = &active.remote_handle {
            let _ = handle
                .cancel_tcpip_forward(
                    active.status.remote_host.clone(),
                    u32::from(active.status.remote_port),
                )
                .await;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "")
                .await;
        }
        true
    }

    /// Stop every active forward rule on server shutdown.
    pub async fn shutdown_all(&self) {
        let all: Vec<Arc<ActiveForward>> =
            self.inner.lock().await.drain().map(|(_, v)| v).collect();
        for active in all {
            active.shutdown.shutdown();
            if let Some(handle) = &active.remote_handle {
                let _ = handle
                    .disconnect(russh::Disconnect::ByApplication, "", "")
                    .await;
            }
        }
    }
}

async fn get_or_reconnect(
    slot: &Mutex<Option<Arc<russh::client::Handle<ssh::SshHandler>>>>,
    server: &ServerConfig,
    config: &ConfigStore,
) -> Result<Arc<russh::client::Handle<ssh::SshHandler>>> {
    if let Some(h) = slot.lock().await.as_ref() {
        return Ok(Arc::clone(h));
    }
    let handle = Arc::new(
        tokio::time::timeout(CONNECT_TIMEOUT, ssh::connect(server, Some(config)))
            .await
            .map_err(|_| anyhow::anyhow!("SSH 连接超时({CONNECT_TIMEOUT:?})"))??,
    );
    let mut guard = slot.lock().await;
    if guard.is_none() {
        *guard = Some(Arc::clone(&handle));
    }
    Ok(guard.as_ref().map(Arc::clone).unwrap_or(handle))
}
