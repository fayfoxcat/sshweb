//! Native Linux `/proc` + `/sys` collector for local `GET
//! /api/ops/host-detail`.
//!
//! Eliminates spawning `sh -c HOST_DETAIL_CMD` (and its `sleep 0.2`, `ps`,
//! `df`, `ss`, `awk` subshells) when inspecting the local machine — cutting
//! cold latency from ~305 ms to a few milliseconds with zero subprocess
//! overhead.

#[cfg(target_os = "linux")]
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::net::{Ipv4Addr, Ipv6Addr};
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
use parking_lot::Mutex;

use super::{
    ConnectionEntry, DiskDetail, GpuDetail, HostConnections, HostDetailResponse, MemoryDetail,
    NetIfaceDetail, ProcessDetail,
};

#[cfg(target_os = "linux")]
pub(super) fn collect_local_host_detail(target: String, name: String) -> HostDetailResponse {
    let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let kernel = {
        let ostype = fs::read_to_string("/proc/sys/kernel/ostype")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "Linux".to_string());
        let osrelease = fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        format!("{ostype} {osrelease} {}", std::env::consts::ARCH)
            .trim()
            .to_string()
    };

    let uptime_secs = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .map(|v| v.max(0.0) as u64)
        .unwrap_or(0);
    let uptime = super::format_uptime(uptime_secs);

    let load = fs::read_to_string("/proc/loadavg")
        .ok()
        .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_default();

    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1);
    let (cpu_phys_cores, cpu_topology) = read_cpu_topology();
    let cpu_temp = read_cpu_temp();
    let gpu = read_local_gpu_detail_cached();
    let memory = read_memory_detail();
    let (disk_io_read_bps, disk_io_write_bps) = read_disk_io_bps(&target);
    let disks = read_disks();
    let networks = read_networks();
    let processes = read_processes(memory.total_kb, uptime_secs);

    HostDetailResponse {
        target,
        name,
        hostname,
        kernel,
        uptime,
        cpu_cores,
        cpu_phys_cores,
        cpu_topology,
        cpu_temp,
        gpu,
        load,
        disk_io_read_bps,
        disk_io_write_bps,
        memory,
        disks,
        networks,
        processes,
    }
}

#[cfg(target_os = "linux")]
fn read_cpu_topology() -> (u32, String) {
    let Ok(entries) = fs::read_dir("/sys/devices/system/cpu") else {
        return (0, String::new());
    };
    let mut phys_cores: HashMap<String, u64> = HashMap::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let s = fname.to_string_lossy();
        if !s.starts_with("cpu") || !s[3..].bytes().all(|b| b.is_ascii_digit()) || s.len() <= 3 {
            continue;
        }
        let path = entry.path();
        let Ok(core_id) = fs::read_to_string(path.join("topology/core_id")) else {
            continue;
        };
        let pkg_id = fs::read_to_string(path.join("topology/physical_package_id"))
            .unwrap_or_else(|_| "0".into());
        let key = format!("{}:{}", pkg_id.trim(), core_id.trim());
        let cap = fs::read_to_string(path.join("cpu_capacity"))
            .or_else(|_| fs::read_to_string(path.join("cpufreq/cpuinfo_max_freq")))
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        phys_cores.entry(key).or_insert(cap);
    }
    let phys_count = phys_cores.len() as u32;
    let mut buckets: BTreeMap<u64, u32> = BTreeMap::new();
    for &cap in phys_cores.values() {
        if cap > 0 {
            *buckets.entry(cap).or_insert(0) += 1;
        }
    }
    let topology = if buckets.len() >= 2 {
        buckets
            .values()
            .rev()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join("+")
    } else {
        String::new()
    };
    (phys_count, topology)
}

#[cfg(target_os = "linux")]
fn read_cpu_temp() -> Option<f64> {
    if let Ok(entries) = fs::read_dir("/sys/class/thermal") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with("thermal_zone") {
                continue;
            }
            let p = entry.path();
            let Ok(zt) = fs::read_to_string(p.join("type")) else {
                continue;
            };
            let zt = zt.trim().to_ascii_lowercase();
            let matches = ["x86_pkg_temp", "cpu", "soc", "core", "k10temp", "acpitz"]
                .iter()
                .any(|k| zt.contains(k));
            if !matches {
                continue;
            }
            if let Some(v) = fs::read_to_string(p.join("temp"))
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|&v| v > 0.0 && v < 150_000.0)
            {
                return Some(((if v > 200.0 { v / 1000.0 } else { v }) * 10.0).round() / 10.0);
            }
        }
    }
    if let Ok(entries) = fs::read_dir("/sys/class/hwmon") {
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(hn) = fs::read_to_string(p.join("name")) else {
                continue;
            };
            let hn = hn.trim().to_ascii_lowercase();
            let matches = [
                "coretemp",
                "k10temp",
                "zenpower",
                "cpu_thermal",
                "soc_thermal",
            ]
            .iter()
            .any(|k| hn.contains(k));
            if !matches {
                continue;
            }
            if let Some(v) = fs::read_to_string(p.join("temp1_input"))
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|&v| v > 0.0 && v < 150_000.0)
            {
                return Some(((if v > 200.0 { v / 1000.0 } else { v }) * 10.0).round() / 10.0);
            }
        }
    }
    None
}

/// Non-blocking cached local GPU detail reader (refreshes every 10 seconds in
/// a background thread so local `host-detail` stays <10 ms). Supports NVIDIA
/// (`nvidia-smi` / WSL), Linux DRM (`amdgpu` / Intel `xe` / `i915`), and WSL2
/// non-NVIDIA host GPUs via `/dev/dxg` + `powershell.exe`.
#[cfg(target_os = "linux")]
fn read_local_gpu_detail_cached() -> Option<GpuDetail> {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct GpuDetailCache {
        value: Mutex<Option<GpuDetail>>,
        last_probe: Mutex<Option<Instant>>,
        in_flight: AtomicBool,
    }
    static CACHE: OnceLock<GpuDetailCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| GpuDetailCache {
        value: Mutex::new(None),
        last_probe: Mutex::new(None),
        in_flight: AtomicBool::new(false),
    });
    let stale = cache
        .last_probe
        .lock()
        .map(|ts| ts.elapsed() >= Duration::from_secs(10))
        .unwrap_or(true);
    if stale
        && cache
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        let probe = move || {
            let val = probe_local_gpu_detail_blocking();
            *cache.value.lock() = val;
            *cache.last_probe.lock() = Some(Instant::now());
            cache.in_flight.store(false, Ordering::Release);
        };
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn_blocking(probe);
        } else {
            std::thread::spawn(probe);
        }
    }
    cache.value.lock().clone()
}

#[cfg(target_os = "linux")]
fn probe_local_gpu_detail_blocking() -> Option<GpuDetail> {
    // 1. NVIDIA (`nvidia-smi` or WSL `/usr/lib/wsl/lib/nvidia-smi`)
    for bin in ["nvidia-smi", "/usr/lib/wsl/lib/nvidia-smi"] {
        if let Ok(out) = std::process::Command::new(bin)
            .args([
                "--query-gpu=name,driver_version,utilization.gpu,temperature.gpu,memory.used,\
                 memory.total,clocks.gr,clocks.max.gr",
                "--format=csv,noheader,nounits",
            ])
            .output()
        {
            if out.status.success() {
                if let Some(line) = String::from_utf8_lossy(&out.stdout).lines().next() {
                    let cols: Vec<&str> = line.split(',').map(str::trim).collect();
                    if !cols.is_empty() && !cols[0].is_empty() {
                        return Some(GpuDetail {
                            name: cols[0].to_string(),
                            driver: cols
                                .get(1)
                                .filter(|s| !s.is_empty())
                                .map(|s| format!("NVIDIA {s}")),
                            utilization: cols.get(2).and_then(|s| s.parse().ok()),
                            temp_c: cols.get(3).and_then(|s| s.parse().ok()),
                            mem_used_mb: cols.get(4).and_then(|s| s.parse().ok()),
                            mem_total_mb: cols.get(5).and_then(|s| s.parse().ok()),
                            freq_mhz: cols.get(6).and_then(|s| s.parse().ok()),
                            max_freq_mhz: cols.get(7).and_then(|s| s.parse().ok()),
                        });
                    }
                }
            }
        }
    }

    // 2. Native Linux DRM (`amdgpu`, Intel `xe` / `i915`, etc.)
    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            if !s.starts_with("card") || s.contains('-') {
                continue;
            }
            let card = entry.path();
            let dev = card.join("device");
            let drv = fs::read_link(dev.join("driver"))
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default();
            if drv.is_empty() || drv == "vgem" || drv == "simpledrm" {
                continue;
            }
            let slot = fs::canonicalize(&dev)
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default();
            let name = if !slot.is_empty() {
                std::process::Command::new("lspci")
                    .args(["-s", &slot])
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .lines()
                            .next()
                            .and_then(|l| l.split_once(": "))
                            .map(|(_, rest)| rest.trim().to_string())
                    })
                    .unwrap_or_else(|| format!("GPU ({drv})"))
            } else {
                format!("GPU ({drv})")
            };
            let utilization = fs::read_to_string(dev.join("gpu_busy_percent"))
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok());
            let mem_used_mb = fs::read_to_string(dev.join("mem_info_vram_used"))
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|b| b / 1_048_576);
            let mem_total_mb = fs::read_to_string(dev.join("mem_info_vram_total"))
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|b| b / 1_048_576);
            let (freq_mhz, max_freq_mhz) = [
                (
                    dev.join("tile0/gt0/freq0/act_freq"),
                    dev.join("tile0/gt0/freq0/max_freq"),
                ),
                (card.join("gt_act_freq_mhz"), card.join("gt_max_freq_mhz")),
                (
                    card.join("gt/gt0/rps_act_freq_mhz"),
                    card.join("gt/gt0/rps_max_freq_mhz"),
                ),
            ]
            .into_iter()
            .find_map(|(a, m)| {
                let av = fs::read_to_string(a).ok()?.trim().parse::<u32>().ok()?;
                let mv = fs::read_to_string(m)
                    .ok()
                    .and_then(|x| x.trim().parse::<u32>().ok());
                Some((Some(av), mv))
            })
            .unwrap_or((None, None));
            let temp_c = fs::read_dir(dev.join("hwmon")).ok().and_then(|mut rd| {
                rd.find_map(|e| {
                    let raw = fs::read_to_string(e.ok()?.path().join("temp1_input")).ok()?;
                    let v = raw.trim().parse::<f64>().ok()?;
                    if v > 0.0 && v < 150_000.0 {
                        Some(((if v > 200.0 { v / 1000.0 } else { v }) * 10.0).round() / 10.0)
                    } else {
                        None
                    }
                })
            });
            return Some(GpuDetail {
                name,
                driver: Some(drv),
                utilization,
                temp_c,
                mem_used_mb,
                mem_total_mb,
                freq_mhz,
                max_freq_mhz,
            });
        }
    }

    // 3. WSL2 non-NVIDIA host GPU via `/dev/dxg` + Windows PowerShell
    if std::path::Path::new("/dev/dxg").exists() {
        let ps = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";
        if std::path::Path::new(ps).is_file() {
            let script = r#"$ErrorActionPreference='SilentlyContinue'
$g=Get-CimInstance Win32_VideoController|Where-Object{$_.Name -and $_.Name -notmatch 'Virtual|Remote|Basic|Oray|GameViewer|Parsec|Citrix|VMware'}|Sort-Object AdapterRAM -Descending|Select-Object -First 1
if($g){
  $tot=[int64]([math]::Round([double]$g.AdapterRAM/1048576))
  $mu=0
  $mc=(Get-Counter '\GPU Adapter Memory(*)\Dedicated Usage').CounterSamples
  if($mc){$mu=[int64]([math]::Round((($mc|Measure-Object CookedValue -Sum).Sum)/1048576))}
  $u=''
  $ec=(Get-Counter '\GPU Engine(*engtype_3D)\Utilization Percentage').CounterSamples
  if($ec){$u=[math]::Round([math]::Min(100,[math]::Max(0,[double](($ec|Measure-Object CookedValue -Sum).Sum))),1)}
  "$($g.Name)`t$($g.DriverVersion)`t$u`t$mu`t$tot"
}"#;
            if let Ok(out) = std::process::Command::new(ps)
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .output()
            {
                if out.status.success() {
                    if let Some(line) = String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .find(|l| l.contains('\t'))
                    {
                        let cols: Vec<&str> = line.split('\t').collect();
                        if !cols.is_empty() && !cols[0].trim().is_empty() {
                            return Some(GpuDetail {
                                name: cols[0].trim().to_string(),
                                driver: cols
                                    .get(1)
                                    .map(|s| s.trim())
                                    .filter(|s| !s.is_empty())
                                    .map(|s| format!("WDDM {s}")),
                                utilization: cols.get(2).and_then(|s| s.trim().parse().ok()),
                                temp_c: None,
                                mem_used_mb: cols
                                    .get(3)
                                    .and_then(|s| s.trim().parse::<u64>().ok())
                                    .filter(|&v| v > 0),
                                mem_total_mb: cols
                                    .get(4)
                                    .and_then(|s| s.trim().parse::<u64>().ok())
                                    .filter(|&v| v > 0),
                                freq_mhz: None,
                                max_freq_mhz: None,
                            });
                        }
                    }
                }
            }
        }
    }

    None
}

#[cfg(target_os = "linux")]
fn read_memory_detail() -> MemoryDetail {
    let Ok(text) = fs::read_to_string("/proc/meminfo") else {
        return MemoryDetail::default();
    };
    let mut mem_total = 0u64;
    let mut mem_avail = 0u64;
    let mut mem_free = 0u64;
    let mut buffers = 0u64;
    let mut cached = 0u64;
    let mut swap_total = 0u64;
    let mut swap_free = 0u64;
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let key = it.next().unwrap_or("");
        let val = it.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        match key {
            "MemTotal:" => mem_total = val,
            "MemAvailable:" => mem_avail = val,
            "MemFree:" => mem_free = val,
            "Buffers:" => buffers = val,
            "Cached:" => cached = val,
            "SwapTotal:" => swap_total = val,
            "SwapFree:" => swap_free = val,
            _ => {}
        }
    }
    let avail = if mem_avail > 0 {
        mem_avail
    } else {
        mem_free + buffers + cached
    };
    let used = mem_total.saturating_sub(avail);
    let percent = if mem_total > 0 {
        ((used as f64 / mem_total as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    MemoryDetail {
        total_kb: mem_total,
        used_kb: used,
        avail_kb: avail,
        percent,
        swap_total_kb: swap_total,
        swap_used_kb: swap_total.saturating_sub(swap_free),
    }
}

#[cfg(target_os = "linux")]
fn is_whole_block_dev(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("sd") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase());
    }
    if let Some(rest) = name.strip_prefix("vd") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase());
    }
    if let Some(rest) = name.strip_prefix("hd") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase());
    }
    if let Some(rest) = name.strip_prefix("xvd") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase());
    }
    if let Some(rest) = name.strip_prefix("nvme") {
        if let Some((a, b)) = rest.split_once('n') {
            return !a.is_empty()
                && a.bytes().all(|c| c.is_ascii_digit())
                && !b.is_empty()
                && b.bytes().all(|c| c.is_ascii_digit());
        }
    }
    if let Some(rest) = name.strip_prefix("mmcblk") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

#[cfg(target_os = "linux")]
fn read_disk_io_bps(target: &str) -> (u64, u64) {
    let Ok(text) = fs::read_to_string("/proc/diskstats") else {
        return (0, 0);
    };
    let mut read_sectors = 0u64;
    let mut write_sectors = 0u64;
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let _major = it.next();
        let _minor = it.next();
        let Some(dev) = it.next() else { continue };
        if !is_whole_block_dev(dev) {
            continue;
        }
        // Field 6 (0-based index 5) = sectors read; field 10 (index 9) =
        // sectors written.
        let r = it.nth(2).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let w = it.nth(3).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        read_sectors = read_sectors.saturating_add(r);
        write_sectors = write_sectors.saturating_add(w);
    }
    super::cache::disk_io_tracker().record(target, read_sectors, write_sectors)
}

#[cfg(target_os = "linux")]
fn read_disks() -> Vec<DiskDetail> {
    const IGNORED_FSTYPES: &[&str] = &[
        "tmpfs",
        "devtmpfs",
        "overlay",
        "squashfs",
        "proc",
        "sysfs",
        "cgroup",
        "cgroup2",
        "devpts",
        "mqueue",
        "hugetlbfs",
        "debugfs",
        "tracefs",
        "securityfs",
        "pstore",
        "configfs",
        "fusectl",
        "binfmt_misc",
        "autofs",
        "nsfs",
        "rpc_pipefs",
        "efivarfs",
    ];
    const IGNORED_SOURCES: &[&str] = &[
        "tmpfs", "devtmpfs", "overlay", "squashfs", "udev", "none", "shm",
    ];

    let Ok(text) = fs::read_to_string("/proc/mounts") else {
        return Vec::new();
    };
    let mut seen_mounts: HashSet<String> = HashSet::new();
    let mut disks = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(fs_name), Some(raw_mount), Some(fstype)) = (it.next(), it.next(), it.next())
        else {
            continue;
        };
        if IGNORED_FSTYPES.contains(&fstype) || IGNORED_SOURCES.contains(&fs_name) {
            continue;
        }
        let mount = raw_mount.replace("\\040", " ");
        if !seen_mounts.insert(mount.clone()) {
            continue;
        }
        let Ok(st) = nix::sys::statvfs::statvfs(mount.as_str()) else {
            continue;
        };
        let frsize = st.fragment_size() as u64;
        let total_kb = st.blocks().saturating_mul(frsize) / 1024;
        if total_kb == 0 {
            continue;
        }
        let free_kb = st.blocks_free().saturating_mul(frsize) / 1024;
        let avail_kb = st.blocks_available().saturating_mul(frsize) / 1024;
        let used_kb = total_kb.saturating_sub(free_kb);
        let denom = used_kb.saturating_add(avail_kb);
        let percent = if denom > 0 {
            ((used_kb as f64 / denom as f64) * 100.0).ceil().min(100.0)
        } else {
            0.0
        };
        disks.push(DiskDetail {
            fs: fs_name.to_string(),
            mount,
            size_kb: total_kb,
            used_kb,
            avail_kb,
            percent,
        });
    }
    disks
}

#[cfg(target_os = "linux")]
#[derive(Clone, Default)]
struct CachedNetAddrs {
    ipv4: HashMap<String, String>,
    ipv6: HashMap<String, String>,
    gw: HashMap<String, String>,
}

/// Interface IPs and default gateway rarely change; read directly via
/// `libc::getifaddrs` + `/proc/net/route` (zero subprocess forks) and cache
/// for 10 seconds.
#[cfg(target_os = "linux")]
fn cached_net_addrs() -> CachedNetAddrs {
    static CACHE: OnceLock<Mutex<Option<(Instant, CachedNetAddrs)>>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = lock.lock();
        if let Some((ts, data)) = guard.as_ref() {
            if ts.elapsed() < Duration::from_secs(10) {
                return data.clone();
            }
        }
    }
    let mut addrs = CachedNetAddrs::default();
    let mut ifap: *mut nix::libc::ifaddrs = std::ptr::null_mut();
    // Safety: `getifaddrs` populates `ifap` on success (0) and we always free
    // it via `freeifaddrs` before returning.
    if unsafe { nix::libc::getifaddrs(&mut ifap) } == 0 && !ifap.is_null() {
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = unsafe { &*cur };
            cur = ifa.ifa_next;
            if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
                continue;
            }
            let iface = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
                .to_string_lossy()
                .into_owned();
            if iface == "lo" || iface.is_empty() {
                continue;
            }
            let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
            if family == nix::libc::AF_INET {
                let sin = unsafe { &*(ifa.ifa_addr as *const nix::libc::sockaddr_in) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                let prefix = if !ifa.ifa_netmask.is_null() {
                    let mask = unsafe { &*(ifa.ifa_netmask as *const nix::libc::sockaddr_in) };
                    u32::from_be(mask.sin_addr.s_addr).count_ones()
                } else {
                    32
                };
                addrs
                    .ipv4
                    .entry(iface)
                    .or_insert_with(|| format!("{ip}/{prefix}"));
            } else if family == nix::libc::AF_INET6 {
                let sin6 = unsafe { &*(ifa.ifa_addr as *const nix::libc::sockaddr_in6) };
                let ip6 = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                let prefix = if !ifa.ifa_netmask.is_null() {
                    let mask = unsafe { &*(ifa.ifa_netmask as *const nix::libc::sockaddr_in6) };
                    mask.sin6_addr
                        .s6_addr
                        .iter()
                        .map(|b| b.count_ones())
                        .sum::<u32>()
                } else {
                    128
                };
                let is_link = (ip6.segments()[0] & 0xffc0) == 0xfe80;
                if !is_link || !addrs.ipv6.contains_key(&iface) {
                    addrs.ipv6.insert(iface, format!("{ip6}/{prefix}"));
                }
            }
        }
        unsafe { nix::libc::freeifaddrs(ifap) };
    }
    if let Ok(route) = fs::read_to_string("/proc/net/route") {
        for line in route.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 && parts[1] == "00000000" {
                if let Ok(gw_hex) = u32::from_str_radix(parts[2], 16) {
                    let b = gw_hex.to_le_bytes();
                    addrs
                        .gw
                        .entry(parts[0].to_string())
                        .or_insert_with(|| format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]));
                }
            }
        }
    }
    *lock.lock() = Some((Instant::now(), addrs.clone()));
    addrs
}

#[cfg(target_os = "linux")]
fn read_networks() -> Vec<NetIfaceDetail> {
    let Ok(text) = fs::read_to_string("/proc/net/dev") else {
        return Vec::new();
    };
    let addrs = cached_net_addrs();
    let mut nets = Vec::new();
    for line in text.lines().skip(2) {
        let Some((raw_iface, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = raw_iface.trim();
        if iface == "lo" || iface.is_empty() {
            continue;
        }
        let vals: Vec<u64> = rest
            .split_whitespace()
            .filter_map(|s| s.parse().ok())
            .collect();
        if vals.len() < 9 {
            continue;
        }
        nets.push(NetIfaceDetail {
            iface: iface.to_string(),
            rx_bytes: vals[0],
            tx_bytes: vals[8],
            ip: addrs.ipv4.get(iface).cloned().unwrap_or_default(),
            ipv6: addrs.ipv6.get(iface).cloned().unwrap_or_default(),
            gateway: addrs.gw.get(iface).cloned().unwrap_or_default(),
        });
    }
    nets
}

#[cfg(target_os = "linux")]
fn uid_to_user_map() -> HashMap<u32, String> {
    let mut map = HashMap::new();
    if let Ok(text) = fs::read_to_string("/etc/passwd") {
        for line in text.lines() {
            let mut parts = line.split(':');
            let (Some(name), Some(_), Some(uid_s)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if let Ok(uid) = uid_s.parse::<u32>() {
                map.insert(uid, name.to_string());
            }
        }
    }
    map
}

#[cfg(target_os = "linux")]
fn read_listening_inodes() -> HashMap<u64, u16> {
    let mut map = HashMap::new();
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 10 || parts[3] != "0A" {
                // 0A = TCP_LISTEN
                continue;
            }
            let Some((_, port_hex)) = parts[1].rsplit_once(':') else {
                continue;
            };
            let (Ok(port), Ok(inode)) =
                (u16::from_str_radix(port_hex, 16), parts[9].parse::<u64>())
            else {
                continue;
            };
            if port > 0 && inode > 0 {
                map.insert(inode, port);
            }
        }
    }
    map
}

#[cfg(target_os = "linux")]
fn read_processes(mem_total_kb: u64, uptime_secs: u64) -> Vec<ProcessDetail> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let users = uid_to_user_map();
    let listen_inodes = read_listening_inodes();
    let page_kb = unsafe { nix::libc::sysconf(nix::libc::_SC_PAGESIZE) }.max(4096) as u64 / 1024;
    let clk_tck = unsafe { nix::libc::sysconf(nix::libc::_SC_CLK_TCK) }.max(1) as f64;
    let mut procs = Vec::new();

    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Ok(pid) = fname.to_string_lossy().parse::<u32>() else {
            continue;
        };
        let p = entry.path();
        let Ok(cmdline_raw) = fs::read(p.join("cmdline")) else {
            continue;
        };
        if cmdline_raw.is_empty() {
            // Skip kernel threads (empty cmdline, equivalent to `[kworker/...]`
            // filter).
            continue;
        }
        let command = cmdline_raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        if command.is_empty() {
            continue;
        }

        let Ok(stat) = fs::read_to_string(p.join("stat")) else {
            continue;
        };
        let Some(rparen) = stat.rfind(')') else {
            continue;
        };
        let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
        if fields.len() < 22 {
            continue;
        }
        let utime: u64 = fields[11].parse().unwrap_or(0);
        let stime: u64 = fields[12].parse().unwrap_or(0);
        let starttime: u64 = fields[19].parse().unwrap_or(0);
        let rss_pages: u64 = fields[21].parse().unwrap_or(0);
        let rss_kb = rss_pages.saturating_mul(page_kb);

        let proc_secs = (uptime_secs as f64 - (starttime as f64 / clk_tck)).max(1.0);
        let cpu_raw = (((utime + stime) as f64 / clk_tck) / proc_secs) * 100.0;
        let cpu = (cpu_raw * 10.0).round() / 10.0;
        let mem = if mem_total_kb > 0 {
            ((rss_kb as f64 / mem_total_kb as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };

        let mut user = String::new();
        if let Ok(status) = fs::read_to_string(p.join("status")) {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("Uid:") {
                    if let Some(uid) = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u32>().ok())
                    {
                        user = users.get(&uid).cloned().unwrap_or_else(|| uid.to_string());
                    }
                    break;
                }
            }
        }

        let mut ports = BTreeSet::new();
        if !listen_inodes.is_empty() {
            if let Ok(fds) = fs::read_dir(p.join("fd")) {
                for fd in fds.flatten() {
                    if let Ok(target) = fs::read_link(fd.path()) {
                        let s = target.to_string_lossy();
                        if let Some(rest) =
                            s.strip_prefix("socket:[").and_then(|x| x.strip_suffix(']'))
                        {
                            if let Ok(inode) = rest.parse::<u64>() {
                                if let Some(&port) = listen_inodes.get(&inode) {
                                    ports.insert(port);
                                }
                            }
                        }
                    }
                }
            }
        }

        procs.push(ProcessDetail {
            pid,
            user,
            cpu,
            mem,
            rss_kb,
            command,
            ports: ports.into_iter().collect(),
        });
    }

    procs.sort_by(|a, b| {
        b.cpu
            .partial_cmp(&a.cpu)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.rss_kb.cmp(&a.rss_kb))
    });
    procs.truncate(300);
    procs
}

#[cfg(target_os = "linux")]
fn parse_proc_ipv4(hex: &str) -> String {
    u32::from_str_radix(hex, 16)
        .map(|v| {
            let b = v.to_le_bytes();
            Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string()
        })
        .unwrap_or_else(|_| "0.0.0.0".to_string())
}

#[cfg(target_os = "linux")]
fn parse_proc_ipv6(hex: &str) -> String {
    if hex.len() != 32 {
        return "::".to_string();
    }
    let mut bytes = [0u8; 16];
    for i in 0..4 {
        let Ok(word) = u32::from_str_radix(&hex[i * 8..i * 8 + 8], 16) else {
            return "::".to_string();
        };
        bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    Ipv6Addr::from(bytes).to_string()
}

#[cfg(target_os = "linux")]
fn tcp_state_name(hex: &str) -> &'static str {
    match hex {
        "01" => "ESTABLISHED",
        "02" => "SYN_SENT",
        "03" => "SYN_RECV",
        "04" => "FIN_WAIT1",
        "05" => "FIN_WAIT2",
        "06" => "TIME_WAIT",
        "07" => "CLOSE",
        "08" => "CLOSE_WAIT",
        "09" => "LAST_ACK",
        "0A" => "LISTEN",
        "0B" => "CLOSING",
        _ => "UNKNOWN",
    }
}

/// Native Linux `/proc/net/{tcp,tcp6,udp,udp6}` + `/proc/<pid>/fd` collector
/// for local `GET /api/ops/host-connections` (zero `sh -c`/`ss` subprocesses).
#[cfg(target_os = "linux")]
pub(super) fn collect_local_host_connections(target: String, name: String) -> HostConnections {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Map socket inode -> (pid, program, exe_path).
    let mut inode_owner: HashMap<u64, (u32, String, String)> = HashMap::new();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let p = entry.path();
            let Ok(fds) = fs::read_dir(p.join("fd")) else {
                continue;
            };
            let mut proc_info: Option<(String, String)> = None;
            for fd in fds.flatten() {
                let Ok(link) = fs::read_link(fd.path()) else {
                    continue;
                };
                let s = link.to_string_lossy();
                let Some(inode) = s
                    .strip_prefix("socket:[")
                    .and_then(|x| x.strip_suffix(']'))
                    .and_then(|x| x.parse::<u64>().ok())
                else {
                    continue;
                };
                let (prog, exe) = proc_info.get_or_insert_with(|| {
                    let comm = fs::read_to_string(p.join("comm"))
                        .map(|c| c.trim().to_string())
                        .unwrap_or_default();
                    let exe = fs::read_link(p.join("exe"))
                        .map(|e| e.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    (comm, exe)
                });
                inode_owner.insert(inode, (pid, prog.clone(), exe.clone()));
            }
        }
    }

    let mut raw_rows = Vec::new();
    let mut listen_ports: HashSet<u16> = HashSet::new();

    for (path, proto, is_v6, is_tcp) in [
        ("/proc/net/tcp", "tcp", false, true),
        ("/proc/net/tcp6", "tcp6", true, true),
        ("/proc/net/udp", "udp", false, false),
        ("/proc/net/udp6", "udp6", true, false),
    ] {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 10 {
                continue;
            }
            let Some((l_ip_hex, l_port_hex)) = parts[1].split_once(':') else {
                continue;
            };
            let Some((r_ip_hex, r_port_hex)) = parts[2].split_once(':') else {
                continue;
            };
            let local_port = u16::from_str_radix(l_port_hex, 16).unwrap_or(0);
            let remote_port = u16::from_str_radix(r_port_hex, 16).unwrap_or(0);
            let local_addr = if is_v6 {
                parse_proc_ipv6(l_ip_hex)
            } else {
                parse_proc_ipv4(l_ip_hex)
            };
            let remote_addr = if is_v6 {
                parse_proc_ipv6(r_ip_hex)
            } else {
                parse_proc_ipv4(r_ip_hex)
            };
            let state = if is_tcp {
                tcp_state_name(parts[3])
            } else if parts[3] == "07" {
                "UNCONN"
            } else {
                "ESTABLISHED"
            };
            let inode = parts[9].parse::<u64>().unwrap_or(0);
            if state == "LISTEN" || (!is_tcp && remote_port == 0) {
                listen_ports.insert(local_port);
            }
            let (pid, program, exe_path) =
                inode_owner
                    .get(&inode)
                    .cloned()
                    .unwrap_or((0, String::new(), String::new()));
            raw_rows.push((
                proto.to_string(),
                state.to_string(),
                local_addr,
                local_port,
                remote_addr,
                remote_port,
                pid,
                program,
                exe_path,
            ));
            if raw_rows.len() >= 600 {
                break;
            }
        }
    }

    let mut entries = Vec::with_capacity(raw_rows.len());
    for (proto, state, local_addr, local_port, remote_addr, remote_port, pid, program, exe_path) in
        raw_rows
    {
        let direction = if state == "LISTEN" || (proto.starts_with("udp") && remote_port == 0) {
            "listen"
        } else if listen_ports.contains(&local_port) {
            "inbound"
        } else {
            "outbound"
        };
        entries.push(ConnectionEntry {
            proto,
            state,
            direction: direction.to_string(),
            local_addr,
            local_port,
            remote_addr,
            remote_port,
            pid,
            program,
            exe_path,
        });
    }

    HostConnections {
        target,
        name,
        timestamp,
        entries,
        note: String::new(),
    }
}
