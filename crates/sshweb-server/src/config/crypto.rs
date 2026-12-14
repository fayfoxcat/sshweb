//! Cryptography (Argon2 + AES-256-GCM), SSH Ed25519 key generation, and
//! ordered atomic file persistence for the encrypted configuration store.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use argon2::Argon2;
use base64::prelude::{Engine as _, BASE64_STANDARD};
use parking_lot::Mutex;
use rand::{rngs::SysRng, TryRng};
use russh::keys::ssh_key;
use serde::{Deserialize, Serialize};

use super::types::StoredKey;

pub(super) const FILE_VERSION: u32 = 1;
pub(super) const SALT_BYTES: usize = 16;
pub(super) const NONCE_BYTES: usize = 12;
pub(super) const KEY_BYTES: usize = 32;
pub(super) const ASSOCIATED_DATA: &[u8] = b"sshx-server-config-v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct EncryptedFile {
    pub(super) version: u32,
    pub(super) salt: String,
    pub(super) nonce: String,
    pub(super) ciphertext: String,
}

/// A fully encrypted configuration file, ready to be written to disk.
///
/// Produced **under** the config lock (serialization + AES-GCM are pure CPU,
/// microseconds) but written **outside** it: the disk write is what can take
/// hundreds of milliseconds on a slow or full disk, and holding the config
/// lock across it made every reader — including `host_key_for` on every SSH
/// connection — queue behind it.
pub(super) struct Snapshot {
    pub(super) file: EncryptedFile,
    pub(super) bytes: Vec<u8>,
}

/// One staged write: the encrypted bytes plus the ticket that orders it
/// against every other write of the same store.
///
/// Tickets are allocated under the config lock and therefore increase in the
/// same order as the state they describe. A writer that finds a strictly newer
/// snapshot already on disk drops its own (see [`PersistTarget::write`]), so
/// two overlapping saves can never end with the older state in the file.
pub(super) struct Staged {
    pub(super) ticket: u64,
    pub(super) snapshot: Snapshot,
}

/// Everything a configuration write needs, cloned out of the store so the
/// write can move to a blocking thread (`ConfigStore` has no `'static`
/// receiver on `&self` paths).
#[derive(Clone)]
pub(super) struct PersistTarget {
    pub(super) path: PathBuf,
    pub(super) encrypted: Arc<Mutex<Option<EncryptedFile>>>,
    pub(super) persist_ticket: Arc<AtomicU64>,
    pub(super) persisted_upto: Arc<AtomicU64>,
    pub(super) persist_lock: Arc<Mutex<()>>,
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
    pub(super) fn write(&self, staged: Staged) -> Result<()> {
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
    pub(super) fn write_in_background(&self, staged: Staged) {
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
    pub(super) fn replace_file(&self, file: EncryptedFile, bytes: &[u8]) -> Result<()> {
        let _guard = self.persist_lock.lock();
        // Every ticket handed out so far describes the *old* state.
        let generation = self.persist_ticket.fetch_add(1, Ordering::SeqCst) + 1;
        self.persisted_upto.store(generation, Ordering::SeqCst);
        write_atomic(&self.path, bytes)?;
        *self.encrypted.lock() = Some(file);
        Ok(())
    }
}

/// Read, parse and version-check an encrypted config file (shared by
/// [`ConfigStore::new`] and the post-persist cache refresh).
pub(super) fn read_encrypted_file_at(path: &Path) -> Result<EncryptedFile> {
    let bytes =
        fs::read(path).with_context(|| format!("cannot read config file {}", path.display()))?;
    let file: EncryptedFile = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid config file {}", path.display()))?;
    if file.version != FILE_VERSION {
        bail!("unsupported config file version {}", file.version);
    }
    Ok(file)
}

pub(super) fn derive_key(password: &str, salt: &[u8; SALT_BYTES]) -> Result<[u8; KEY_BYTES]> {
    let mut key = [0u8; KEY_BYTES];
    Argon2::default()
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|err| anyhow::anyhow!("failed to derive config key: {err}"))?;
    Ok(key)
}

pub(super) fn random_array<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    SysRng.try_fill_bytes(&mut bytes).expect("OS RNG failed");
    bytes
}

/// Generate a fresh Ed25519 keypair (32 random seed bytes → keypair), encoded
/// as an OpenSSH-format private key with a `sshweb-<id>` comment.
pub(super) fn generate_key(name: String) -> Result<StoredKey> {
    let id = sshweb_core::rand_alphanumeric(16);
    let seed = random_array::<32>();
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

pub(super) fn decode_fixed<const N: usize>(encoded: &str) -> Result<[u8; N]> {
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
pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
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

/// Constant-time byte comparison (used for the setup key, which is not hashed).
pub(super) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
