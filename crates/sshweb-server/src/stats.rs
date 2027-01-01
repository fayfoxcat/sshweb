//! System statistics for the server (CPU, memory, network, time).
//!
//! CPU usage and network rates are derived from `/proc/stat` and
//! `/proc/net/dev` deltas between successive samples; memory usage is read
//! from `/proc/meminfo`. On unsupported platforms these report zero.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;
use serde::Serialize;

/// One consistent snapshot of the machine's raw counters.
///
/// All four counters (plus the timestamp) are read together, so the deltas of
/// two snapshots describe the *same* interval — see 已知坑 48.
#[derive(Debug, Clone, Copy, Default)]
struct Counters {
    cpu_busy: u64,
    cpu_total: u64,
    rx: u64,
    tx: u64,
    time_ms: u64,
}

impl Counters {
    /// Read every counter of this machine once (blocking `/proc` reads; run it
    /// off the async runtime, see [`SystemStats::sample`]).
    fn read() -> Self {
        let (cpu_busy, cpu_total) = cpu_counters();
        let (rx, tx) = network_counters();
        Self {
            cpu_busy,
            cpu_total,
            rx,
            tx,
            time_ms: now_ms(),
        }
    }
}

/// One computed sample of the local machine, ready to be published.
#[derive(Debug, Clone)]
pub(crate) struct Sample {
    /// CPU usage percentage (0.0 to 100.0).
    pub cpu: f64,
    /// Memory usage percentage (0.0 to 100.0).
    pub memory: f64,
    /// Root filesystem (`/`) disk usage percentage (0.0 to 100.0).
    pub disk: f64,
    /// Primary GPU utilization percentage (0.0 to 100.0, discrete GPU
    /// preferred), `None` if unavailable.
    pub gpu: Option<f64>,
    /// Load average string (`"0.42 0.38 0.35"`), empty if unavailable.
    pub load: String,
    /// Download (host receive) rate in bytes/second.
    pub down: f64,
    /// Upload (host transmit) rate in bytes/second.
    pub up: f64,
    /// Unix time in seconds.
    pub time: u64,
    /// Raw byte delta behind `down` and the interval it was divided by. Only
    /// read by tests, which need them to prove that overlapping samples
    /// attribute every byte exactly once.
    #[cfg(test)]
    pub rx_delta: u64,
    /// Raw byte delta behind `up` (see `rx_delta`).
    #[cfg(test)]
    pub tx_delta: u64,
    /// Interval the deltas above were measured over, in milliseconds.
    #[cfg(test)]
    pub dt_ms: u64,
}

/// Minimum interval between fresh local `/proc` snapshots. Concurrent or
/// rapid `/api/stats` requests within this window share the same snapshot
/// instead of re-reading `/proc` and serializing behind the lock.
const LOCAL_STATS_TTL: Duration = Duration::from_millis(500);

/// Tracks the previous counter snapshot to compute rates over an interval.
///
/// The state is a plain value behind a [`Mutex`], **not** a set of atomics: the
/// "read the counters → compute deltas → store the new baseline" sequence has
/// to be one atomic step. With per-field `swap`s two concurrent `/api/stats`
/// requests (the frontend polls once a second) could take each other's
/// baseline, so one saw Δ≈0 (rate 0) while the other divided a real delta by
/// a ~0 ms interval (a spike). See 已知坑 48.
#[derive(Debug)]
pub struct SystemStats {
    last: Mutex<Counters>,
    /// Coalesced short-TTL snapshot shared across concurrent `/api/stats`
    /// polls.
    cached: Mutex<Option<(Instant, Sample)>>,
    /// Single-flight gate around a fresh `/proc` read (sub-millisecond).
    sample_gate: Mutex<()>,
}

impl Default for SystemStats {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemStats {
    /// Create a new stats tracker, initializing the baseline sample.
    pub fn new() -> Self {
        Self::seeded(Counters::read())
    }

    /// A tracker whose first sample is compared against `baseline` (also used
    /// by the tests, which need a known starting point).
    fn seeded(baseline: Counters) -> Self {
        Self {
            last: Mutex::new(baseline),
            cached: Mutex::new(None),
            sample_gate: Mutex::new(()),
        }
    }

    /// Sample every local counter once and compute the deltas against the
    /// previous sample, coalescing concurrent or rapid polls within
    /// [`LOCAL_STATS_TTL`].
    ///
    /// GPU utilization is refreshed asynchronously on a low-frequency cadence
    /// so `/api/stats` never blocks on `nvidia-smi`.
    pub(crate) fn sample(&self) -> Sample {
        if let Some(hit) = self.fresh_cached() {
            return hit;
        }
        let _gate = self.sample_gate.lock();
        if let Some(hit) = self.fresh_cached() {
            return hit;
        }
        let mut s = self.sample_with(|| (Counters::read(), memory_usage()));
        s.disk = disk_usage();
        s.gpu = gpu_usage_cached();
        s.load = load_average();
        *self.cached.lock() = Some((Instant::now(), s.clone()));
        s
    }

    fn fresh_cached(&self) -> Option<Sample> {
        let guard = self.cached.lock();
        let (ts, sample) = guard.as_ref()?;
        if ts.elapsed() < LOCAL_STATS_TTL {
            Some(sample.clone())
        } else {
            None
        }
    }

    /// [`Self::sample`] with an injectable counter source, so the update
    /// sequence can be tested deterministically. `read` runs **inside** the
    /// lock: that is what makes the read → compute → store sequence atomic
    /// (and what keeps the synthetic counters in the tests strictly ordered).
    fn sample_with<R>(&self, read: R) -> Sample
    where
        R: FnOnce() -> (Counters, f64),
    {
        let mut last = self.last.lock();
        let (cur, memory) = read();
        let prev = std::mem::replace(&mut *last, cur);
        let dt_ms = cur.time_ms.saturating_sub(prev.time_ms);
        let (down, up) = rates((prev.rx, prev.tx), (cur.rx, cur.tx), dt_ms);
        Sample {
            cpu: cpu_percent(
                (prev.cpu_busy, prev.cpu_total),
                (cur.cpu_busy, cur.cpu_total),
            ),
            memory,
            disk: 0.0,
            gpu: None,
            load: String::new(),
            down,
            up,
            time: cur.time_ms / 1000,
            #[cfg(test)]
            rx_delta: cur.rx.saturating_sub(prev.rx),
            #[cfg(test)]
            tx_delta: cur.tx.saturating_sub(prev.tx),
            #[cfg(test)]
            dt_ms,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Byte-rate of a counter delta over `dt_ms` milliseconds.
fn bytes_per_sec(delta: u64, dt_ms: u64) -> f64 {
    delta as f64 * 1000.0 / dt_ms.max(1) as f64
}

/// `(download, upload)` rates between two network counter snapshots taken
/// `dt_ms` apart (both from the **same** pair of snapshots, so the two rates
/// describe the same interval).
///
/// `dt_ms` is clamped to at least 1 ms: two samples taken within the same
/// millisecond must not divide by ~0 and report a multi-GB/s spike.
fn rates(prev: (u64, u64), cur: (u64, u64), dt_ms: u64) -> (f64, f64) {
    let dt_ms = dt_ms.max(1);
    (
        bytes_per_sec(cur.0.saturating_sub(prev.0), dt_ms),
        bytes_per_sec(cur.1.saturating_sub(prev.1), dt_ms),
    )
}

/// CPU usage percentage between two `(busy, total)` jiffy snapshots.
fn cpu_percent(prev: (u64, u64), cur: (u64, u64)) -> f64 {
    let busy_delta = cur.0.saturating_sub(prev.0);
    let total_delta = cur.1.saturating_sub(prev.1);
    if total_delta == 0 {
        0.0
    } else {
        (busy_delta as f64 / total_delta as f64) * 100.0
    }
}

#[cfg(target_os = "linux")]
fn cpu_counters() -> (u64, u64) {
    let Ok(text) = std::fs::read_to_string("/proc/stat") else {
        return (0, 0);
    };
    let Some(line) = text.lines().next() else {
        return (0, 0);
    };
    let mut fields = line.split_whitespace();
    let _cpu = fields.next();
    let values: Vec<u64> = fields.filter_map(|x| x.parse().ok()).collect();
    if values.len() < 4 {
        return (0, 0);
    }
    // user nice system idle iowait irq softirq steal
    let idle = values[3] + values.get(4).copied().unwrap_or(0);
    let total: u64 = values.iter().sum();
    (total.saturating_sub(idle), total)
}

#[cfg(target_os = "linux")]
fn network_counters() -> (u64, u64) {
    // Sum receive and transmit bytes across all interfaces, excluding loopback.
    let Ok(text) = std::fs::read_to_string("/proc/net/dev") else {
        return (0, 0);
    };
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in text.lines().skip(2) {
        let mut parts = line.split_whitespace();
        let iface = parts.next().unwrap_or("");
        if iface.starts_with("lo:") {
            continue;
        }
        let values: Vec<u64> = parts.filter_map(|x| x.parse().ok()).collect();
        if values.len() >= 9 {
            rx += values[0]; // receive bytes
            tx += values[8]; // transmit bytes
        }
    }
    (rx, tx)
}

#[cfg(target_os = "linux")]
fn memory_usage() -> f64 {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
        return 0.0;
    };
    let mut total = 0u64;
    let mut available = 0u64;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let key = parts.next().unwrap_or("");
        let value = parts.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        match key {
            "MemTotal:" => total = value,
            "MemAvailable:" => available = value,
            _ => {}
        }
    }
    if total == 0 {
        0.0
    } else {
        ((total.saturating_sub(available)) as f64 / total as f64) * 100.0
    }
}

#[cfg(target_os = "linux")]
fn disk_usage() -> f64 {
    let Ok(st) = nix::sys::statvfs::statvfs("/") else {
        return 0.0;
    };
    let total = st.blocks();
    if total == 0 {
        return 0.0;
    }
    let avail = st.blocks_available();
    (total.saturating_sub(avail)) as f64 / total as f64 * 100.0
}

#[cfg(target_os = "linux")]
fn load_average() -> String {
    let Ok(text) = std::fs::read_to_string("/proc/loadavg") else {
        return String::new();
    };
    let parts: Vec<&str> = text.split_whitespace().take(3).collect();
    parts.join(" ")
}

#[cfg(not(target_os = "linux"))]
fn cpu_counters() -> (u64, u64) {
    (0, 0)
}

#[cfg(not(target_os = "linux"))]
fn network_counters() -> (u64, u64) {
    (0, 0)
}

#[cfg(not(target_os = "linux"))]
fn memory_usage() -> f64 {
    0.0
}

#[cfg(not(target_os = "linux"))]
fn disk_usage() -> f64 {
    0.0
}

#[cfg(not(target_os = "linux"))]
fn load_average() -> String {
    String::new()
}

/// Non-blocking cached GPU utilization reader.
///
/// `nvidia-smi` takes ~40–60 ms per invocation and serializes under concurrent
/// calls. We return the last cached reading immediately (0 ms) and refresh at
/// most once every 3 seconds in a single background task, short-circuiting
/// `nvidia-smi` permanently once `ENOENT` is observed.
#[cfg(target_os = "linux")]
fn gpu_usage_cached() -> Option<f64> {
    struct GpuCache {
        value: Mutex<Option<f64>>,
        last_probe: Mutex<Option<Instant>>,
        in_flight: AtomicBool,
        nvidia_missing: AtomicBool,
    }
    static CACHE: OnceLock<GpuCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| GpuCache {
        value: Mutex::new(None),
        last_probe: Mutex::new(None),
        in_flight: AtomicBool::new(false),
        nvidia_missing: AtomicBool::new(false),
    });

    const GPU_REFRESH_INTERVAL: Duration = Duration::from_secs(3);
    let needs_refresh = {
        let guard = cache.last_probe.lock();
        guard
            .map(|ts| ts.elapsed() >= GPU_REFRESH_INTERVAL)
            .unwrap_or(true)
    };
    if needs_refresh
        && cache
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        let probe = move || {
            let val = gpu_usage_blocking(&cache.nvidia_missing);
            *cache.value.lock() = val;
            *cache.last_probe.lock() = Some(Instant::now());
            cache.in_flight.store(false, Ordering::Release);
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(probe);
        } else {
            std::thread::spawn(probe);
        }
    }

    *cache.value.lock()
}

#[cfg(not(target_os = "linux"))]
fn gpu_usage_cached() -> Option<f64> {
    None
}

/// Sample primary GPU utilization (0..100), preferring discrete GPUs
/// (`nvidia-smi`, then non-Intel
/// `/sys/class/drm/card*/device/gpu_busy_percent`).
#[cfg(target_os = "linux")]
fn gpu_usage_blocking(nvidia_missing: &AtomicBool) -> Option<f64> {
    if !nvidia_missing.load(Ordering::Relaxed) {
        let mut found_bin = false;
        for bin in ["nvidia-smi", "/usr/lib/wsl/lib/nvidia-smi"] {
            match std::process::Command::new(bin)
                .args([
                    "--query-gpu=utilization.gpu",
                    "--format=csv,noheader,nounits",
                ])
                .output()
            {
                Ok(out) => {
                    found_bin = true;
                    if out.status.success() {
                        if let Some(first) = String::from_utf8_lossy(&out.stdout).lines().next() {
                            if let Ok(v) = first.trim().parse::<f64>() {
                                return Some(v.clamp(0.0, 100.0));
                            }
                        }
                    }
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    found_bin = true;
                    break;
                }
            }
        }
        if !found_bin {
            nvidia_missing.store(true, Ordering::Relaxed);
        }
    }
    let drm = std::fs::read_dir("/sys/class/drm").ok()?;
    let mut fallback: Option<f64> = None;
    for entry in drm.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if !s.starts_with("card") || s.contains('-') {
            continue;
        }
        let dev = entry.path().join("device");
        let busy_path = dev.join("gpu_busy_percent");
        let Ok(raw) = std::fs::read_to_string(&busy_path) else {
            continue;
        };
        let Ok(val) = raw.trim().parse::<f64>() else {
            continue;
        };
        let val = val.clamp(0.0, 100.0);
        let vendor = std::fs::read_to_string(dev.join("vendor"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if vendor != "0x8086" {
            return Some(val);
        }
        if fallback.is_none() {
            fallback = Some(val);
        }
    }
    if let Some(v) = fallback {
        return Some(v);
    }
    // Intel iGPU fallback: `xe` (`device/tile0/gt0/gtidle/idle_residency_ms`)
    // and `i915` (`gt/gt0/rc6_residency_ms` / `power/rc6_residency_ms`).
    if let Some(v) = intel_igpu_busy_percent() {
        return Some(v);
    }
    // WSL2 non-NVIDIA GPU fallback (AMD / Intel on Windows host via `/dev/dxg`):
    // query Windows host GPU 3D engine utilization via `powershell.exe` on this
    // background thread (never blocks `/api/stats`).
    wsl_host_gpu_busy_percent()
}

#[cfg(target_os = "linux")]
fn wsl_host_gpu_busy_percent() -> Option<f64> {
    if !std::path::Path::new("/dev/dxg").exists() {
        return None;
    }
    let ps = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";
    if !std::path::Path::new(ps).is_file() {
        return None;
    }
    let out = std::process::Command::new(ps)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$ErrorActionPreference='SilentlyContinue';$cs=(Get-Counter '\\GPU \
             Engine(*engtype_3D)\\Utilization \
             Percentage').CounterSamples;if($cs){$s=($cs|Measure-Object CookedValue \
             -Sum).Sum;[math]::Round([math]::Min(100,[math]::Max(0,[double]$s)),1)}",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.trim().parse::<f64>().ok())
        .map(|v| v.clamp(0.0, 100.0))
}

/// Compute Intel iGPU utilization from cumulative idle residency counters
/// (`xe` `idle_residency_ms` or `i915` `rc6_residency_ms`) using the delta
/// since the previous sample: `busy% = clamp(100 - Δidle / Δwall * 100)`.
#[cfg(target_os = "linux")]
fn intel_igpu_busy_percent() -> Option<f64> {
    static PREV: OnceLock<Mutex<Option<(Instant, u64)>>> = OnceLock::new();
    let cur_idle = read_intel_idle_residency_ms()?;
    let now = Instant::now();
    let lock = PREV.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock();
    let busy = match *guard {
        Some((prev_at, prev_idle)) => {
            let dt_ms = now.duration_since(prev_at).as_secs_f64() * 1000.0;
            if dt_ms >= 50.0 {
                let d_idle = cur_idle.saturating_sub(prev_idle) as f64;
                (100.0 - (d_idle / dt_ms) * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            }
        }
        None => 0.0,
    };
    *guard = Some((now, cur_idle));
    Some((busy * 10.0).round() / 10.0)
}

#[cfg(target_os = "linux")]
fn read_intel_idle_residency_ms() -> Option<u64> {
    let drm = std::fs::read_dir("/sys/class/drm").ok()?;
    for entry in drm.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if !s.starts_with("card") || s.contains('-') {
            continue;
        }
        let card = entry.path();
        for rel in [
            "device/tile0/gt0/gtidle/idle_residency_ms",
            "gt/gt0/rc6_residency_ms",
            "power/rc6_residency_ms",
        ] {
            if let Ok(raw) = std::fs::read_to_string(card.join(rel)) {
                if let Ok(ms) = raw.trim().parse::<u64>() {
                    return Some(ms);
                }
            }
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
fn gpu_usage_blocking(_nvidia_missing: &AtomicBool) -> Option<f64> {
    None
}

// ---- Remote host statistics ----------------------------------------------

/// Combined statistics for one host (local or remote), used by the nav bar
/// and serialized directly as the `/api/stats` payload.
#[derive(Debug, Clone, Default, Serialize)]
pub struct HostStats {
    /// CPU usage percentage (0.0 to 100.0).
    pub cpu: f64,
    /// Memory usage percentage (0.0 to 100.0).
    pub memory: f64,
    /// Root filesystem (`/`) disk usage percentage (0.0 to 100.0).
    #[serde(default)]
    pub disk: f64,
    /// Primary GPU utilization percentage (0.0 to 100.0), when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<f64>,
    /// System load average (`1m 5m 15m`), empty when unavailable.
    #[serde(default)]
    pub load: String,
    /// Network download rate in bytes/second (host receive).
    pub down: f64,
    /// Network upload rate in bytes/second (host transmit).
    pub up: f64,
    /// Unix time in seconds.
    pub time: u64,
}

impl HostStats {
    /// Whether at least one sample has been received (`time` is set by the
    /// first sample, so a zero time means "not available yet"). Only used by
    /// unit tests — live consumers read `time` directly, so this stays out of
    /// the production surface.
    #[cfg(test)]
    pub fn available(&self) -> bool {
        self.time != 0
    }
}

/// Remote sample collector: parses the tagged lines emitted by
/// [`REMOTE_STATS_CMD`] (`CS`/`CP`/`MM`/`NR`/`DK`/`LD`/`TS`) and computes
/// CPU/network rates from deltas between successive samples.
#[derive(Debug, Default)]
pub struct RemoteStatsTracker {
    cpu_busy: Option<u64>,
    cpu_total: Option<u64>,
    /// Direct CPU usage percentage (0..100) for targets without `/proc/stat`
    /// jiffy counters (e.g. macOS `top` sample).
    cpu_pct: Option<f64>,
    rx: u64,
    tx: u64,
    memory: f64,
    disk: f64,
    gpu: Option<f64>,
    load: String,
    prev_cpu: Option<(u64, u64)>,
    prev_rx: u64,
    prev_tx: u64,
    prev_time: u64,
    stats: HostStats,
}

impl RemoteStatsTracker {
    /// Feed one trimmed line of output from the remote sampler.
    pub fn push(&mut self, line: &str) {
        let mut parts = line.split_whitespace();
        let tag = parts.next().unwrap_or("");
        match tag {
            "CS" => {
                if let Some(busy) = parts.next().and_then(|x| x.parse().ok()) {
                    if let Some(total) = parts.next().and_then(|x| x.parse().ok()) {
                        self.cpu_busy = Some(busy);
                        self.cpu_total = Some(total);
                    }
                }
            }
            "CP" => {
                if let Some(pct) = parts.next().and_then(|x| x.parse::<f64>().ok()) {
                    self.cpu_pct = Some(pct.clamp(0.0, 100.0));
                }
            }
            "MM" => {
                if let (Some(total), Some(avail)) = (
                    parts.next().and_then(|x| x.parse::<u64>().ok()),
                    parts.next().and_then(|x| x.parse::<u64>().ok()),
                ) {
                    if total > 0 {
                        self.memory = (total.saturating_sub(avail)) as f64 / total as f64 * 100.0;
                    }
                }
            }
            "NR" => {
                if let (Some(rx), Some(tx)) = (
                    parts.next().and_then(|x| x.parse::<u64>().ok()),
                    parts.next().and_then(|x| x.parse::<u64>().ok()),
                ) {
                    self.rx += rx;
                    self.tx += tx;
                }
            }
            "DK" => {
                if let Some(pct) = parts
                    .next()
                    .and_then(|x| x.trim_end_matches('%').parse::<f64>().ok())
                {
                    self.disk = pct.clamp(0.0, 100.0);
                }
            }
            "GP" => {
                if let Some(raw) = parts.next() {
                    if let Ok(v) = raw.trim().trim_end_matches('%').parse::<f64>() {
                        self.gpu = Some(v.clamp(0.0, 100.0));
                    }
                }
            }
            "LD" => {
                let loads: Vec<&str> = parts.take(3).collect();
                if !loads.is_empty() {
                    self.load = loads.join(" ");
                }
            }
            "TS" => {
                if let Some(time) = parts.next().and_then(|x| x.parse::<u64>().ok()) {
                    self.finalize_sample(time);
                }
            }
            _ => {}
        }
    }

    /// Returns the latest computed statistics for the host.
    pub fn last(&self) -> &HostStats {
        &self.stats
    }

    /// Compute rates when a full sample (with a fresh timestamp) arrives.
    fn finalize_sample(&mut self, time: u64) {
        let mut cpu = 0.0;
        if let Some(pct) = self.cpu_pct.take() {
            cpu = pct;
        } else if let (Some(busy), Some(total)) = (self.cpu_busy, self.cpu_total) {
            if let Some((prev_busy, prev_total)) = self.prev_cpu {
                let busy_delta = busy.saturating_sub(prev_busy);
                let total_delta = total.saturating_sub(prev_total);
                if total_delta > 0 {
                    cpu = busy_delta as f64 / total_delta as f64 * 100.0;
                }
            }
            self.prev_cpu = Some((busy, total));
        }

        let dt = time.saturating_sub(self.prev_time);
        let (up, down) = if self.prev_time != 0 && dt > 0 {
            let rx_delta = self.rx.saturating_sub(self.prev_rx);
            let tx_delta = self.tx.saturating_sub(self.prev_tx);
            // `dt` is in seconds; `bytes_per_sec` takes milliseconds.
            (
                bytes_per_sec(tx_delta, dt * 1000),
                bytes_per_sec(rx_delta, dt * 1000),
            )
        } else {
            (0.0, 0.0)
        };

        // The first sample has no cpu/rate deltas yet; keep rates at zero but
        // publish the timestamp so the UI stops showing placeholders.
        self.stats = HostStats {
            cpu,
            memory: self.memory,
            disk: self.disk,
            gpu: self.gpu,
            load: self.load.clone(),
            down,
            up,
            time,
        };
        self.prev_rx = self.rx;
        self.prev_tx = self.tx;
        self.prev_time = time;
        self.rx = 0;
        self.tx = 0;
        self.cpu_busy = None;
        self.cpu_total = None;
    }
}

/// Command executed on the remote host to sample host metrics once per second.
///
/// Linux reads `/proc` (`stat`, `meminfo`, `net/dev`, `loadavg`) plus `df`;
/// macOS (`Darwin`) uses `top -l 2 -n 0 -s 1`, `sysctl`, `vm_stat`, `netstat`,
/// and `df` (avoiding `/proc` and GNU-awk `systime()`).
///
/// Each sample emits `CS` (busy/total jiffies) or `CP` (direct CPU%), `MM`
/// (memtotal / memavail in KiB), an `NR` line per non-loopback interface
/// (rx / tx bytes), `DK` (root disk%), `LD` (1/5/15m load), and `TS` (unix
/// seconds) last to commit the sample.
const REMOTE_STATS_CMD: &str = r#"LC_ALL=C; export LC_ALL; PATH="$PATH:/usr/sbin:/sbin"
if [ "$(uname -s 2>/dev/null)" = Darwin ]; then
while :; do
t0=$(date +%s 2>/dev/null)
top -l 2 -n 0 -s 1 2>/dev/null | awk '
/^CPU usage:/ { for (i=1; i<=NF; i++) if ($(i+1) ~ /^idle/) { v=$i; gsub(/%/, "", v); p=100-(v+0) } }
END { if (p != "") printf "CP %.2f\n", (p < 0 ? 0 : (p > 100 ? 100 : p)) }
'
mt=$(sysctl -n hw.memsize 2>/dev/null)
vm_stat 2>/dev/null | awk -v mt="$mt" '
NR==1 { for (i=1; i<=NF; i++) if ($i ~ /^[0-9]+$/) ps=$i+0 }
/^Pages active:/ { gsub(/\./, "", $NF); active=$NF+0 }
/^Pages wired down:/ { gsub(/\./, "", $NF); wired=$NF+0 }
/^Pages purgeable:/ { gsub(/\./, "", $NF); purg=$NF+0 }
/^Anonymous pages:/ { gsub(/\./, "", $NF); anon=$NF+0 }
/^Pages occupied by compressor:/ { gsub(/\./, "", $NF); comp=$NF+0 }
END {
  if (ps <= 0) ps=4096
  tk=int((mt+0)/1024)
  if (tk > 0) {
    up=(anon > 0 ? (anon > purg ? anon - purg : 0) : active) + wired + comp
    uk=int(up * ps / 1024)
    if (uk > tk) uk=tk
    printf "MM %.0f %.0f\n", tk, tk - uk
  }
}
'
netstat -ibn 2>/dev/null | awk '$3 ~ /^<Link#/ && NF >= 10 { n=$1; gsub(/\*$/, "", n); if (n ~ /^lo[0-9]*$/ || seen[n]++) next; rx=$(NF-4); tx=$(NF-1); if (rx ~ /^[0-9]+$/ && tx ~ /^[0-9]+$/) printf "NR %s %s\n", rx, tx }'
sysctl -n vm.loadavg 2>/dev/null | tr -d '{}' | awk 'NF >= 3 { printf "LD %s %s %s\n", $1, $2, $3 }'
(df -Pk /System/Volumes/Data 2>/dev/null || df -Pk / 2>/dev/null) | awk 'NR==2 && $2+0 > 0 { printf "DK %.1f%%\n", ($2-$4)*100/$2 }'
ioreg -r -d 1 -w 0 -c IOAccelerator 2>/dev/null | grep -oE '"(Device Utilization %|GPU Activity\(%\))"[ ]*=[ ]*[0-9]+' | grep -oE '[0-9]+' | awk 'BEGIN{m=-1}{if($1+0>m)m=$1+0}END{if(m>=0)printf "GP %.1f\n",(m>100?100:m)}'
t1=$(date +%s 2>/dev/null)
printf 'TS %s\n' "$t1"
[ "$t1" = "$t0" ] && sleep 1
done
else
_gpu_prev_idle=""
_gpu_prev_t=""
while :; do
awk '
FILENAME ~ /\/stat$/ && /^cpu / { tot=0; idle=0; for (i=2;i<=NF;i++){ tot+=$i; if (i==5||i==6) idle+=$i } printf "CS %.0f %.0f\n", tot-idle, tot }
FILENAME ~ /\/meminfo$/ && /^MemTotal:/ { mt=$2 }
FILENAME ~ /\/meminfo$/ && /^MemAvailable:/ { printf "MM %s %s\n", mt, $2; has=1 }
FILENAME ~ /\/meminfo$/ && /^MemFree:/ { free=$2 }
FILENAME ~ /\/net\/dev$/ && /^ *[A-Za-z0-9_.-]+:/ { sub(":", " "); if ($1 != "lo" && NF >= 10) printf "NR %s %s\n", $2, $10 }
FILENAME ~ /\/loadavg$/ { printf "LD %s %s %s\n", $1, $2, $3 }
END { if (!has && mt > 0) printf "MM %s %s\n", mt, free }
' /proc/stat /proc/meminfo /proc/net/dev /proc/loadavg 2>/dev/null
df -P / 2>/dev/null | awk 'NR==2 { printf "DK %s\n", $5 }'
if command -v nvidia-smi >/dev/null 2>&1; then
  nvidia-smi --query-gpu=utilization.gpu --format=csv,noheader,nounits 2>/dev/null | head -n 1 | awk '{printf "GP %.1f\n", $1}'
elif [ -x /usr/lib/wsl/lib/nvidia-smi ]; then
  /usr/lib/wsl/lib/nvidia-smi --query-gpu=utilization.gpu --format=csv,noheader,nounits 2>/dev/null | head -n 1 | awk '{printf "GP %.1f\n", $1}'
else
  fb=""
  found=""
  for g in /sys/class/drm/card*/device/gpu_busy_percent; do
    [ -r "$g" ] || continue
    v=$(cat "$(dirname "$g")/vendor" 2>/dev/null)
    if [ "$v" != "0x8086" ]; then awk '{printf "GP %.1f\n", $1; exit}' "$g"; found=1; break; fi
    [ -z "$fb" ] && fb="$g"
  done
  if [ -z "$found" ] && [ -n "$fb" ]; then
    awk '{printf "GP %.1f\n", $1; exit}' "$fb"
    found=1
  fi
  if [ -z "$found" ]; then
    _gf=""
    for _cand in \
      /sys/class/drm/card[0-9]*/device/tile0/gt0/gtidle/idle_residency_ms \
      /sys/class/drm/card[0-9]*/gt/gt0/rc6_residency_ms \
      /sys/class/drm/card[0-9]*/power/rc6_residency_ms; do
      if [ -r "$_cand" ]; then _gf="$_cand"; break; fi
    done
    if [ -n "$_gf" ]; then
      _gi=$(cat "$_gf" 2>/dev/null)
      _gt=$(awk '{printf "%.0f", $1*1000}' /proc/uptime 2>/dev/null)
      if [ -n "$_gi" ] && [ -n "$_gt" ]; then
        if [ -n "$_gpu_prev_idle" ] && [ -n "$_gpu_prev_t" ]; then
          awk -v a="$_gpu_prev_idle" -v b="$_gi" -v t0="$_gpu_prev_t" -v t1="$_gt" 'BEGIN{
            dt=t1-t0; di=b-a;
            if (dt <= 0) { printf "GP 0.0\n"; exit }
            if (di < 0) di=0;
            u=100.0 - (di * 100.0 / dt);
            if (u < 0) u=0; if (u > 100) u=100;
            printf "GP %.1f\n", u;
          }'
        else
          printf "GP 0.0\n"
        fi
        _gpu_prev_idle="$_gi"
        _gpu_prev_t="$_gt"
      fi
    fi
  fi
fi
printf 'TS %s\n' "$(date +%s 2>/dev/null)"
sleep 1
done
fi"#;

const WINDOWS_STATS_PS: &str = r#"[Console]::OutputEncoding=[Text.Encoding]::UTF8
$ErrorActionPreference='SilentlyContinue'
$ProgressPreference='SilentlyContinue'
Add-Type -AssemblyName Microsoft.VisualBasic
$ci=New-Object Microsoft.VisualBasic.Devices.ComputerInfo
$hasNv=[bool](Get-Command nvidia-smi -CommandType Application)
$prevBusy=$null;$prevTot=$null;$gpuTick=0;$lastGpu=$null
while($true){
$t0=[Environment]::TickCount
$tm=[int64]($ci.TotalPhysicalMemory/1024)
$am=[int64]($ci.AvailablePhysicalMemory/1024)
if($tm -gt 0){"MM $tm $am"}
[System.Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces()|?{$_.NetworkInterfaceType -ne 'Loopback'}|%{
$st=$_.GetIPStatistics()
if($_.OperationalStatus -eq 'Up' -or $st.BytesReceived -gt 0 -or $st.BytesSent -gt 0){"NR $([int64]$st.BytesReceived) $([int64]$st.BytesSent)"}
}
$cd=[System.IO.DriveInfo]::GetDrives()|?{$_.Name -eq 'C:\' -and $_.IsReady -and $_.TotalSize -gt 0}|Select -First 1
if($cd){"DK {0:F1}%" -f ((($cd.TotalSize-$cd.AvailableFreeSpace)/$cd.TotalSize)*100)}
$pr=Get-CimInstance Win32_PerfRawData_PerfOS_Processor -Filter "Name='_Total'"
if($pr){
$idle=[uint64]$pr.PercentIdleTime;$tot=[uint64]$pr.Timestamp_Sys100NS
if($prevTot -ne $null -and $tot -gt $prevTot){
$dt=$tot-$prevTot;$di=if($idle -ge $prevBusy){$idle-$prevBusy}else{0}
"CP {0:F1}" -f [math]::Min(100,[math]::Max(0,(1.0-($di/$dt))*100.0))
}
$prevBusy=$idle;$prevTot=$tot
}
if($hasNv){
$g=(& nvidia-smi --query-gpu=utilization.gpu --format=csv,noheader,nounits 2>$null|Select -First 1)
if($g -match '^\s*\d+(\.\d+)?\s*$'){$lastGpu=$g.Trim()}
}elseif(($gpuTick % 15) -eq 1){
$cs=(Get-Counter '\GPU Engine(*engtype_3D)\Utilization Percentage').CounterSamples
$s=$cs|Measure CookedValue -Sum
if($s -and $s.Count -gt 0){$lastGpu="{0:F1}" -f [math]::Min(100,[math]::Max(0,[double]$s.Sum))}
}
$gpuTick++
if($lastGpu -ne $null){"GP $lastGpu"}
"TS $([int64][DateTimeOffset]::UtcNow.ToUnixTimeSeconds())"
$el=[Environment]::TickCount-$t0
if($el -lt 1000){Start-Sleep -Milliseconds (1000-$el)}
}"#;

/// Open a second exec channel on the SSH connection that samples the remote
/// host's metrics once per second.
///
/// Linux / macOS run [`REMOTE_STATS_CMD`]; native Windows OpenSSH runs
/// [`WINDOWS_STATS_PS`] via `-EncodedCommand`.
///
/// The command keeps running until the channel is closed; the caller reads the
/// data with [`russh::Channel::wait`] and feeds it to [`RemoteStatsDecoder`].
pub(crate) async fn stats_channel(
    target_key: &str,
    handle: &russh::client::Handle<crate::ssh::SshHandler>,
) -> anyhow::Result<russh::Channel<russh::client::Msg>> {
    let os = crate::ssh::detect_remote_os_cached(target_key, handle).await;
    let channel = handle.channel_open_session().await?;
    if os == crate::ssh::RemoteOs::Windows {
        let cmd = crate::ssh::ps_encoded_cmd(WINDOWS_STATS_PS);
        channel.exec(true, cmd.as_str()).await?;
    } else {
        channel.exec(true, REMOTE_STATS_CMD).await?;
    }
    Ok(channel)
}

/// Incremental decoder for the remote sampler's tagged line stream.
#[derive(Debug, Default)]
pub struct RemoteStatsDecoder {
    tracker: RemoteStatsTracker,
    buf: crate::utils::LineBuffer,
    published_time: u64,
}

impl RemoteStatsDecoder {
    /// Feed a raw chunk of output from the stats channel.
    ///
    /// Returns `true` when a complete new sample was parsed (caller should
    /// publish `latest()` into the session).
    pub fn decode(&mut self, data: &[u8]) -> bool {
        let tracker = &mut self.tracker;
        let buf = &mut self.buf;
        buf.feed(data, |line| {
            if let Ok(text) = std::str::from_utf8(line) {
                tracker.push(text.trim());
            }
        });
        let time = self.tracker.last().time;
        if time != self.published_time {
            self.published_time = time;
            true
        } else {
            false
        }
    }

    /// The most recently computed stats, if any sample arrived yet.
    pub fn latest(&self) -> &HostStats {
        self.tracker.last()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(tracker: &mut RemoteStatsTracker, sample: &str) {
        for line in sample.lines() {
            tracker.push(line);
        }
    }

    #[test]
    fn remote_tracker_computes_rates() {
        let mut tracker = RemoteStatsTracker::default();
        lines(
            &mut tracker,
            "CS 100 200\nMM 8000 4000\nNR 1000 2000\nTS 100\n",
        );
        // First sample publishes the timestamp but has no deltas yet.
        let first = tracker.last().clone();
        assert!(first.available());
        assert_eq!(first.time, 100);
        assert_eq!(first.cpu, 0.0);
        assert_eq!(first.up, 0.0);
        lines(
            &mut tracker,
            "CS 200 300\nMM 8000 4000\nNR 1500 2500\nNR 100 100\nTS 101\n",
        );
        let stats = tracker.last().clone();
        assert!(stats.available());
        assert!((stats.cpu - 100.0).abs() < 0.01);
        assert!((stats.memory - 50.0).abs() < 0.01);
        assert!((stats.down - 600.0).abs() < 0.01);
        assert!((stats.up - 600.0).abs() < 0.01);
        assert_eq!(stats.time, 101);
    }

    #[test]
    fn remote_tracker_supports_direct_cpu_percent_for_macos() {
        let mut tracker = RemoteStatsTracker::default();
        lines(
            &mut tracker,
            "CP 23.45\nMM 16777216 8388608\nNR 10000 5000\nLD 1.50 1.25 1.10\nDK 61.5%\nTS 1000\n",
        );
        let first = tracker.last().clone();
        assert!(first.available());
        assert!((first.cpu - 23.45).abs() < 0.01);
        assert!((first.memory - 50.0).abs() < 0.01);
        assert!((first.disk - 61.5).abs() < 0.01);
        assert_eq!(first.load, "1.50 1.25 1.10");

        lines(
            &mut tracker,
            "CP 40.00\nMM 16777216 8388608\nNR 12000 9000\nLD 1.60 1.30 1.12\nDK 61.5%\nTS 1002\n",
        );
        let second = tracker.last().clone();
        assert!((second.cpu - 40.0).abs() < 0.01);
        assert!((second.down - 1000.0).abs() < 0.01);
        assert!((second.up - 2000.0).abs() < 0.01);
    }

    #[test]
    fn remote_tracker_resets_between_samples() {
        let mut tracker = RemoteStatsTracker::default();
        lines(&mut tracker, "CS 100 200\nMM 8000 2000\nNR 10 10\nTS 100\n");
        lines(&mut tracker, "CS 200 300\nMM 8000 1000\nNR 20 20\nTS 101\n");
        let stats = tracker.last().clone();
        assert!((stats.memory - 87.5).abs() < 0.01);
        assert!((stats.down - 10.0).abs() < 0.01);
        assert!((stats.cpu - 100.0).abs() < 0.01);
    }

    #[test]
    fn windows_stats_cmd_fits_cmd_exe_limit() {
        let cmd = crate::ssh::ps_encoded_cmd(WINDOWS_STATS_PS);
        assert!(
            cmd.len() < 7500,
            "WINDOWS_STATS_PS encoded command too long for cmd.exe: {} bytes",
            cmd.len()
        );
    }

    /// The `(down, up)` order and the 1 ms floor: a sample pair taken in the
    /// same millisecond must not divide by zero and report a spike.
    #[test]
    fn rates_keep_the_down_up_order_and_clamp_the_interval() {
        // 1 KiB received, 2 KiB sent over 100 ms.
        let (down, up) = rates((1_000, 5_000), (2_024, 7_048), 100);
        assert!((down - 10_240.0).abs() < 0.01);
        assert!((up - 20_480.0).abs() < 0.01);

        // dt = 0 → treated as 1 ms (not infinity / not zero).
        let (down, up) = rates((0, 0), (10, 20), 0);
        assert!((down - 10_000.0).abs() < 0.01);
        assert!((up - 20_000.0).abs() < 0.01);

        // A counter reset is not a negative delta.
        let (down, up) = rates((100, 100), (10, 10), 1_000);
        assert_eq!(down, 0.0);
        assert_eq!(up, 0.0);
    }

    /// Overlapping samples must not steal each other's baseline: every byte of
    /// a counter delta has to be attributed to exactly one interval, and no
    /// sample may report a spike from dividing a real delta by a ~0 ms
    /// interval (已知坑 48's other half — the previous implementation used
    /// per-field `swap`s, so two concurrent `/api/stats` polls each saw Δ≈0).
    #[test]
    fn concurrent_samples_attribute_every_byte_once() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;

        // A synthetic counter that advances by a fixed step on every read, so
        // the sum of all reported deltas must equal the total advance.
        let tick = Arc::new(AtomicU64::new(1_000));
        let stats = Arc::new(SystemStats::seeded(Counters {
            cpu_busy: 50,
            cpu_total: 100,
            rx: 0,
            tx: 0,
            time_ms: 0,
        }));
        const SAMPLES: u64 = 64;
        let mut handles = Vec::new();
        for _ in 0..SAMPLES {
            let stats = Arc::clone(&stats);
            let tick = Arc::clone(&tick);
            handles.push(std::thread::spawn(move || {
                stats.sample_with(move || {
                    let n = tick.fetch_add(1, Ordering::SeqCst);
                    (
                        Counters {
                            cpu_busy: 50 + n,
                            cpu_total: 100 + n,
                            rx: n * 1_000,
                            tx: n * 2_000,
                            time_ms: n,
                        },
                        42.0,
                    )
                })
            }));
        }
        let samples: Vec<Sample> = handles.into_iter().flat_map(|h| h.join()).collect();

        // Each sample ran under the lock, so the intervals partition the
        // counter space: deltas add up to the final minus the initial value.
        let down_bytes: u64 = samples.iter().map(|s| s.rx_delta).sum();
        let up_bytes: u64 = samples.iter().map(|s| s.tx_delta).sum();
        let last = tick.load(Ordering::SeqCst) - 1;
        assert_eq!(down_bytes, last * 1_000, "every received byte once");
        assert_eq!(up_bytes, last * 2_000, "every sent byte once");

        // No sample ever divided by a zero interval, and none saw a spike.
        for sample in &samples {
            assert!(sample.dt_ms >= 1, "the interval is clamped to 1 ms");
            assert!(sample.down.is_finite() && sample.up.is_finite());
            assert!(sample.down <= (SAMPLES as f64) * 1_000.0 * 1_000.0);
        }
        // CPU keeps the (busy, total) ratio: 50 busy of 100 total per tick.
        assert_eq!(samples.last().unwrap().memory, 42.0);
        assert!((samples.last().unwrap().cpu - 100.0).abs() < 0.01);
        assert_eq!(
            samples.last().unwrap().up,
            samples.last().unwrap().down * 2.0
        );
    }

    /// A plain sequential sample pair: the second sample reports the delta of
    /// the first, and the first one has no history (rate 0, not a spike).
    #[test]
    fn sequential_samples_report_the_interval_delta() {
        let stats = SystemStats::seeded(Counters {
            cpu_busy: 100,
            cpu_total: 200,
            rx: 1_000,
            tx: 2_000,
            time_ms: 10_000,
        });
        let first = stats.sample_with(|| {
            (
                Counters {
                    cpu_busy: 100,
                    cpu_total: 200,
                    rx: 1_000,
                    tx: 2_000,
                    time_ms: 10_000,
                },
                0.0,
            )
        });
        assert_eq!(first.cpu, 0.0);
        assert_eq!(first.down, 0.0);
        assert_eq!(first.up, 0.0);
        assert_eq!(first.time, 10);

        let second = stats.sample_with(|| {
            (
                Counters {
                    cpu_busy: 150,
                    cpu_total: 400,
                    rx: 1_000 + 4_000,
                    tx: 2_000 + 8_000,
                    time_ms: 11_000,
                },
                25.0,
            )
        });
        // 50 busy of 200 total jiffies.
        assert!((second.cpu - 25.0).abs() < 0.01);
        assert!((second.down - 4_000.0).abs() < 0.01);
        assert!((second.up - 8_000.0).abs() < 0.01);
        assert_eq!(second.memory, 25.0);
        assert_eq!(second.time, 11);
    }
}
