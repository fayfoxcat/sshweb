//! Architecture / distribution detection for the server list.
//!
//! The list shows a 28 px distro logo and the target's architecture in front of
//! `user@host:port`. Both come from **one** `exec` probe on the connection the
//! user is already opening (`web/keys.rs::test_connection`), so decorating the
//! list costs no extra SSH handshake.
//!
//! Two normalisations happen **server-side**, deliberately:
//! * `uname -m` → a short stable label (`x86_64`, `x86`, `ARM64`, `ARM`, …).
//!   The frontend would otherwise need a table of two dozen machine strings,
//!   and every browser tab would have to know it;
//! * `/etc/os-release` (+ the legacy `*-release` files) → an **icon id** that
//!   matches `static/distro/<id>.svg`.
//!
//! The raw values (`machine`, `distro_name`) travel along so the tooltip can
//! say `armv7l` / `Linx GNU/Linux 6.0.100 (buster)` instead of the bare label.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Detected architecture + distribution of an SSH target.
///
/// Persisted inside the saved server config (`ServerConfig::system`), so the
/// list keeps its icon between page loads and only re-probes when the user
/// adds, edits or connects (开发记录文档 坑 109).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    /// Short display label for the CPU architecture: `x86_64`, `x86` (32-bit),
    /// `ARM64`, `ARM`, `RISC-V`, … Empty when it could not be determined.
    pub arch: String,
    /// Raw `uname -m` output (`armv7l`, `i686`, …) — tooltip only.
    pub machine: String,
    /// Icon id, i.e. the file stem of `static/distro/<id>.svg`. `tux` when the
    /// distribution is not recognised, so the UI always has an image and never
    /// needs a "no icon" branch.
    pub distro: String,
    /// Human-readable distribution name (`PRETTY_NAME`), tooltip only.
    pub distro_name: String,
}

/// The icon used when nothing matches. Also the icon the UI falls back to when
/// an id has no file (a stale persisted value from an older build).
pub const FALLBACK_ICON: &str = "tux";

/// Probe script: one exec channel, three sections separated by markers.
///
/// `@@BEGIN@@` swallows any login banner that a forced-command / shell profile
/// prints before our first command — without it a banner line could be parsed
/// as `ARCH=…`. Everything is best-effort (`2>/dev/null`, `|| true` behaviour
/// via `;`), because the target may be a minimal BusyBox system.
///
/// `/etc/os-release` covers every systemd-era distribution (Debian, Ubuntu,
/// RHEL 7+, Kylin, UOS, Linx, openEuler, Anolis, …). The legacy `*-release`
/// loop is the fallback for pre-systemd robots: those files have no `KEY=VALUE`
/// shape, so their text is scanned for keywords instead.
///
/// Neither of those exists on **macOS** (or on a Windows sshd), so a third
/// source is needed there: `uname -s` names the OS family, and on Darwin
/// `sw_vers` provides the display name. Emitting them as `SYS=` /
/// `MACOS_NAME=` `MACOS_VERSION=` keeps a single parser (see 已知坑 122).
const PROBE_CMD: &str = concat!(
    "echo '@@BEGIN@@'; ",
    "echo \"SYS=$(uname -s 2>/dev/null)\"; ",
    "echo \"ARCH=$(uname -m 2>/dev/null)\"; ",
    "echo '@@OS@@'; ",
    "cat /etc/os-release 2>/dev/null; cat /usr/lib/os-release 2>/dev/null; ",
    "if [ \"$(uname -s 2>/dev/null)\" = Darwin ]; then ",
    "echo \"MACOS_NAME=$(/usr/bin/sw_vers -productName 2>/dev/null)\"; ",
    "echo \"MACOS_VERSION=$(/usr/bin/sw_vers -productVersion 2>/dev/null)\"; ",
    "fi; ",
    "echo '@@REL@@'; ",
    "for f in /etc/linx-release /etc/kylin-release /etc/neokylin-release ",
    "/etc/redhat-release /etc/system-release /etc/debian_version /etc/lsb-release; ",
    "do if [ -f \"$f\" ]; then echo \"FILE=$f\"; head -n 20 \"$f\"; fi; done",
);

/// Alias → icon id. Every icon id must have a file in `static/distro/`
/// (the extraction script writes exactly this set).
///
/// Ordered: exact `ID` matches win, then `ID_LIKE` tokens, then keywords.
const DISTRO_ALIASES: &[(&str, &str)] = &[
    // ---- Debian family ------------------------------------------------
    ("debian", "debian"),
    ("ubuntu", "ubuntu"),
    ("kubuntu", "kubuntu"),
    ("xubuntu", "xubuntu"),
    ("lubuntu", "lubuntu"),
    ("kdeneon", "kdeneon"),
    ("neon", "kdeneon"),
    ("linuxmint", "mint"),
    ("mint", "mint"),
    ("lmde", "mint"),
    ("pop", "popos"),
    ("popos", "popos"),
    ("zorin", "zorin"),
    ("mx", "mx"),
    ("kali", "kali"),
    ("parrot", "parrot"),
    ("raspbian", "raspios"),
    ("raspios", "raspios"),
    ("devuan", "debian"),
    ("antix", "debian"),
    ("linuxlite", "ubuntu"),
    ("peppermint", "ubuntu"),
    ("tails", "tails"),
    ("qubes", "qubes"),
    ("chromeos", "chromeos"),
    ("fydeos", "fydeos"),
    // Chinese Debian derivatives: they report their own ID but are
    // Ubuntu/Debian based, and each has its own logo.
    ("deepin", "deepin"),
    ("uos", "uos"),
    ("uniontech", "uos"),
    ("ubuntukylin", "ubuntukylin"),
    ("tux", "tux"),
    // ---- RPM family ---------------------------------------------------
    ("rhel", "rhel"),
    ("redhat", "rhel"),
    ("centos", "centos"),
    ("rocky", "rocky"),
    ("almalinux", "alma"),
    ("alma", "alma"),
    ("ol", "oracle"),
    ("oracle", "oracle"),
    ("fedora", "fedora"),
    ("nobara", "fedora"),
    ("bazzite", "fedora"),
    ("amzn", "amazon"),
    ("amazon", "amazon"),
    ("openeuler", "openeuler"),
    ("anolis", "anolis"),
    ("opencloudos", "opencloudos"),
    ("kylin", "kylin"),
    ("neokylin", "neokylin"),
    ("openkylin", "openkylin"),
    ("redflag", "redflag"),
    ("funde", "funde"),
    // 凝思 Linx: the deployed enterprise box reports `ID=Linx`.
    ("linx", "linx"),
    ("sle", "sle"),
    ("sles", "sle"),
    ("sled", "sle"),
    ("opensuse", "opensuse"),
    ("opensuse-leap", "opensuse"),
    ("opensuse-tumbleweed", "opensuse"),
    ("suse", "opensuse"),
    // ---- Arch family --------------------------------------------------
    ("arch", "arch"),
    ("archlinux", "arch"),
    ("manjaro", "manjaro"),
    ("endeavouros", "endeavouros"),
    ("cachyos", "cachyos"),
    ("artix", "artix"),
    // ---- Independent --------------------------------------------------
    ("alpine", "alpine"),
    ("gentoo", "gentoo"),
    ("nixos", "nixos"),
    ("void", "void"),
    ("slackware", "slackware"),
    ("solus", "solus"),
    ("steamos", "steamos"),
    // ---- Non-Linux SSH targets ---------------------------------------
    ("windows", "win11"),
    ("msys", "win11"),
    ("cygwin", "win11"),
    ("macos", "macos"),
    ("darwin", "macos"),
];

/// Keyword → icon id, for the legacy `*-release` text files and for
/// `PRETTY_NAME`s whose `ID` we do not recognise (`Kylin Linux Advanced
/// Server` on an image that ships no `ID=` line, say).
const DISTRO_KEYWORDS: &[(&str, &str)] = &[
    ("linx", "linx"),
    ("kylin", "kylin"),
    ("neokylin", "neokylin"),
    ("uniontech", "uos"),
    ("opencloudos", "opencloudos"),
    ("openeuler", "openeuler"),
    ("anolis", "anolis"),
    ("red flag", "redflag"),
    ("redflag", "redflag"),
    ("funde", "funde"),
    ("centos", "centos"),
    ("red hat", "rhel"),
    ("rhel", "rhel"),
    ("rocky", "rocky"),
    ("almalinux", "alma"),
    ("oracle", "oracle"),
    ("fedora", "fedora"),
    ("amazon", "amazon"),
    ("suse", "opensuse"),
    ("debian", "debian"),
    ("ubuntu", "ubuntu"),
    ("mint", "mint"),
    ("manjaro", "manjaro"),
    ("arch", "arch"),
    ("alpine", "alpine"),
    ("gentoo", "gentoo"),
    ("nixos", "nixos"),
    ("slackware", "slackware"),
    ("solus", "solus"),
    ("kali", "kali"),
    ("deepin", "deepin"),
    ("uos", "uos"),
    ("steamos", "steamos"),
    ("void", "void"),
];

/// Normalise a `uname -m` value into the short label the list shows.
///
/// 32-bit x86 needs its own label: `i686`/`i386` targets are common on old
/// enterprise boxes and "x86" must not be confused with "x86_64" in a list
/// where the two sit side by side.
pub fn arch_label(machine: &str) -> String {
    let machine = machine.trim().to_ascii_lowercase();
    match machine.as_str() {
        "x86_64" | "amd64" | "x64" => "x86_64",
        "i386" | "i486" | "i586" | "i686" | "x86" | "ia32" => "x86",
        "aarch64" | "aarch64_be" | "arm64" | "armv8b" | "armv8a" => "ARM64",
        "arm" | "armv5l" | "armv6l" | "armv7l" | "armv8l" | "armhf" => "ARM",
        "mips" | "mipsel" => "MIPS",
        "mips64" | "mips64el" => "MIPS64",
        "ppc" | "ppc32" => "PPC",
        "ppc64" | "ppc64le" | "powerpc64" => "PPC64",
        "s390" => "S390",
        "s390x" => "S390X",
        "riscv32" => "RISC-V32",
        "riscv64" => "RISC-V64",
        "loongarch64" | "loong64" => "LoongArch64",
        "sparc" | "sparc64" => "SPARC64",
        _ => "",
    }
    .to_string()
}

/// Split one line of `os-release` into `(key, value)`, dropping the quotes
/// `PRETTY_NAME="…"` carries (a quoted value is what `update-locale`-style
/// files produce, and leaving the quotes in the tooltip looks broken).
fn unquote(value: &str) -> String {
    let value = value.trim();
    let bytes = value.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

/// Parse the `KEY=VALUE` body of `/etc/os-release`.
fn parse_os_release(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            if !key.is_empty() {
                map.insert(key.to_string(), unquote(value));
            }
        }
    }
    map
}

/// Icon id decided by the **kernel name alone** (`uname -s`), or `None` for a
/// system the `/etc/os-release` path can answer.
///
/// `Darwin` and the Cygwin/MSYS/MinGW kernels have **no `/etc/os-release` and
/// no legacy `*-release` file at all**, so the two Linux sources are not merely
/// empty there — they are the wrong question (已知坑 122). A macOS target must
/// be recognised here, otherwise every Mac falls back to Tux.
fn os_family_icon(kernel: &str) -> Option<&'static str> {
    let kernel = kernel.trim().to_ascii_lowercase();
    if kernel.contains("darwin") {
        Some("macos")
    } else if kernel.contains("mingw")
        || kernel.contains("msys")
        || kernel.contains("cygwin")
        || kernel.contains("windows")
    {
        Some("win11")
    } else {
        None
    }
}

/// Resolve a distribution to an icon id.
///
/// Order matters and mirrors how `os-release` is specified: `ID` first, then
/// each `ID_LIKE` token (a derivative normally declares its parents there),
/// then keywords over everything textual we have. Unknown → [`FALLBACK_ICON`].
fn icon_for(id: &str, id_like: &str, name: &str, legacy: &str) -> String {
    let id = id.trim().to_ascii_lowercase();
    if !id.is_empty() {
        if let Some((_, icon)) = DISTRO_ALIASES.iter().find(|(alias, _)| *alias == id) {
            return (*icon).to_string();
        }
    }
    for token in id_like.split_whitespace() {
        let token = token.to_ascii_lowercase();
        if let Some((_, icon)) = DISTRO_ALIASES.iter().find(|(alias, _)| *alias == token) {
            return (*icon).to_string();
        }
    }
    // Keyword scan: the name first (a recognised vendor string), then the
    // legacy release files (older images have no os-release at all).
    let haystack = format!(
        "{}\n{}\n{}",
        id,
        name.to_ascii_lowercase(),
        legacy.to_ascii_lowercase()
    );
    for (keyword, icon) in DISTRO_KEYWORDS {
        if haystack.contains(keyword) {
            return (*icon).to_string();
        }
    }
    FALLBACK_ICON.to_string()
}

/// Parse the whole probe output into a [`SystemInfo`].
///
/// Tolerant by construction: every field is optional and an empty result is a
/// valid answer (the UI then shows the fallback icon and no arch chip).
pub fn parse_probe(text: &str) -> SystemInfo {
    let mut kernel = String::new();
    let mut machine = String::new();
    let mut os_release = String::new();
    let mut legacy = String::new();
    let mut section = 0u8;
    for line in text.lines() {
        match line.trim() {
            "@@BEGIN@@" => {
                section = 0;
                continue;
            }
            "@@OS@@" => {
                section = 1;
                continue;
            }
            "@@REL@@" => {
                section = 2;
                continue;
            }
            _ => {}
        }
        match section {
            0 => {
                if let Some(rest) = line.trim().strip_prefix("ARCH=") {
                    machine = rest.trim().to_string();
                } else if let Some(rest) = line.trim().strip_prefix("SYS=") {
                    kernel = rest.trim().to_string();
                }
            }
            1 => {
                os_release.push_str(line);
                os_release.push('\n');
            }
            _ => {
                legacy.push_str(line);
                legacy.push('\n');
            }
        }
    }

    let fields = parse_os_release(&os_release);
    let get = |key: &str| fields.get(key).map(String::as_str).unwrap_or("");
    let pretty = get("PRETTY_NAME");
    let mut name = if !pretty.is_empty() {
        pretty.to_string()
    } else if !get("NAME").is_empty() {
        get("NAME").to_string()
    } else if !get("DISTRIB_DESCRIPTION").is_empty() {
        get("DISTRIB_DESCRIPTION").to_string()
    } else {
        // Legacy-only host: first `FILE=` block's first line is its banner
        // (`Linx 6.0.100`-style), which is exactly what we want in a tooltip.
        legacy
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("FILE="))
            .unwrap_or("")
            .to_string()
    };

    // macOS has no `os-release`: its display name comes from `sw_vers`
    // (`MACOS_NAME` / `MACOS_VERSION`, emitted by the probe) and its identity
    // from `uname -s` (已知坑 122).
    let family = os_family_icon(&kernel);
    if family == Some("macos") && name.is_empty() {
        let product = {
            let product = get("MACOS_NAME");
            if product.is_empty() {
                "macOS"
            } else {
                product
            }
        };
        let version = get("MACOS_VERSION");
        name = if version.is_empty() {
            product.to_string()
        } else {
            format!("{product} {version}")
        };
    } else if family == Some("win11") && name.is_empty() {
        let product = {
            let product = get("WIN_NAME");
            if product.is_empty() {
                "Windows"
            } else {
                product
            }
        };
        let version = get("WIN_VER");
        name = if version.is_empty() {
            product.to_string()
        } else {
            format!("{product} ({version})")
        };
    }

    let id = get("ID");
    let id_like = get("ID_LIKE");
    SystemInfo {
        arch: arch_label(&machine),
        machine,
        // The kernel comes first: on Darwin every `/etc/os-release` lookup is
        // vacuously empty, and an unconditional keyword scan over an empty
        // haystack can only ever produce the Tux fallback.
        distro: family
            .map(str::to_string)
            .unwrap_or_else(|| icon_for(id, id_like, &name, &legacy)),
        distro_name: name,
    }
}

/// Run [`PROBE_CMD`] over an established connection and parse the result.
///
/// Returns `None` only when the channel cannot be opened at all; a target that
/// answers with empty output still yields a [`SystemInfo`] (fallback icon, no
/// arch). Only **stdout** is collected: a shell profile's banner goes to
/// stderr on some hosts and would otherwise be parsed as data.
/// Hard cap on stdout collected from [`PROBE_CMD`] (64 KiB) and wall-clock
/// timeout so a hanging or noisy remote host cannot pin the task or exhaust
/// memory.
const MAX_PROBE_OUTPUT_BYTES: usize = 64 * 1024;
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

const WINDOWS_PROBE_PS: &str = r#"[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$ErrorActionPreference = 'SilentlyContinue'
$os = Get-CimInstance Win32_OperatingSystem
$name = if ($os -and $os.Caption) { $os.Caption.Trim() } else { 'Windows' }
$ver = if ($os -and $os.Version) { $os.Version.Trim() } else { '' }
$arch = $env:PROCESSOR_ARCHITECTURE
if (-not $arch -and $os) { $arch = $os.OSArchitecture }
Write-Output '@@BEGIN@@'
Write-Output 'SYS=Windows'
Write-Output ("ARCH=" + $arch)
Write-Output '@@OS@@'
Write-Output ("WIN_NAME=" + $name)
Write-Output ("WIN_VER=" + $ver)
Write-Output '@@REL@@'"#;

pub async fn probe_remote(
    handle: &russh::client::Handle<crate::ssh::SshHandler>,
) -> Option<SystemInfo> {
    use crate::ssh::ChannelEvent;

    let run_probe = |cmd: String| async move {
        let mut channel = handle.channel_open_session().await.ok()?;
        channel.exec(true, cmd.as_str()).await.ok()?;
        let mut output = Vec::new();
        loop {
            match channel.wait().await {
                Some(msg) => match crate::ssh::channel_event(Some(msg)) {
                    ChannelEvent::Data(data) => {
                        let room = MAX_PROBE_OUTPUT_BYTES.saturating_sub(output.len());
                        if room > 0 {
                            output.extend_from_slice(&data[..data.len().min(room)]);
                        }
                        if output.len() >= MAX_PROBE_OUTPUT_BYTES {
                            break;
                        }
                    }
                    ChannelEvent::Closed => break,
                    _ => {}
                },
                None => break,
            }
        }
        Some(parse_probe(&String::from_utf8_lossy(&output)))
    };

    tokio::time::timeout(PROBE_TIMEOUT, async {
        let info = run_probe(PROBE_CMD.to_string()).await?;
        if info.distro == FALLBACK_ICON && info.arch.is_empty() {
            // Native Windows OpenSSH (`cmd.exe` / PowerShell) cannot run the
            // POSIX probe; retry via encoded PowerShell only when the POSIX
            // probe yielded nothing at all.
            if let Ok(out) = crate::ssh::exec_capture(
                handle,
                "cmd /c echo %OS%",
                256,
                std::time::Duration::from_secs(3),
            )
            .await
            {
                if out.stdout.to_ascii_lowercase().contains("windows_nt") {
                    if let Some(win_info) =
                        run_probe(crate::ssh::ps_encoded_cmd(WINDOWS_PROBE_PS)).await
                    {
                        if win_info.distro != FALLBACK_ICON || !win_info.arch.is_empty() {
                            return Some(win_info);
                        }
                    }
                }
            }
        }
        Some(info)
    })
    .await
    .ok()
    .flatten()
}

/// Legacy release files, probed in order. Only the ones that exist are read;
/// their content is scanned for vendor keywords (they have no `KEY=VALUE`
/// shape — `/etc/redhat-release` is a single sentence).
const LEGACY_RELEASE_FILES: [&str; 7] = [
    "/etc/linx-release",
    "/etc/kylin-release",
    "/etc/neokylin-release",
    "/etc/redhat-release",
    "/etc/system-release",
    "/etc/debian_version",
    "/etc/lsb-release",
];

/// Architecture + distribution of **this** machine (the one running
/// sshweb-server), for the 「本机」 row of the server list.
///
/// Reads `/etc/os-release` and the legacy files with `std::fs`; call it from a
/// blocking context (`spawn_blocking`), like every other local file read
/// (已知坑 11). `std::env::consts::ARCH` is the compile-time architecture and
/// therefore always present, which makes the arch chip work even on an
/// unreadable `/etc`.
pub fn probe_local() -> SystemInfo {
    // Compile-time architecture, but in `uname -m` spelling so it lines up with
    // what the probe returns for remote hosts (`x86_64`, not
    // `x86_64-unknown-…`).
    let machine = match std::env::consts::ARCH {
        "x86" => "i686",
        "powerpc" => "ppc",
        "powerpc64" => "ppc64",
        other => other,
    }
    .to_string();
    // Kernel name, from the compile-time OS: a macOS build of the server has no
    // `/etc/os-release` either, so the same 已知坑 122 rule must apply here.
    let kernel = match std::env::consts::OS {
        "macos" => "Darwin",
        "windows" => "Windows",
        other => other,
    }
    .to_string();
    let mut os_release = String::new();
    for path in ["/etc/os-release", "/usr/lib/os-release"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            os_release = text;
            break;
        }
    }
    let mut legacy = String::new();
    for path in LEGACY_RELEASE_FILES {
        if let Ok(text) = std::fs::read_to_string(path) {
            legacy.push_str(text.trim_end());
            legacy.push('\n');
        }
    }
    let fields = parse_os_release(&os_release);
    let get = |key: &str| fields.get(key).map(String::as_str).unwrap_or("");
    let family = os_family_icon(&kernel);
    let mut name = if !get("PRETTY_NAME").is_empty() {
        get("PRETTY_NAME").to_string()
    } else if !get("NAME").is_empty() {
        get("NAME").to_string()
    } else {
        String::new()
    };
    if family == Some("macos") && name.is_empty() {
        name = "macOS".to_string();
    }
    SystemInfo {
        arch: arch_label(&machine),
        machine,
        distro: family
            .map(str::to_string)
            .unwrap_or_else(|| icon_for(get("ID"), get("ID_LIKE"), &name, &legacy)),
        distro_name: name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arch_labels_put_32_bit_x86_apart_from_x86_64() {
        assert_eq!(arch_label("x86_64"), "x86_64");
        assert_eq!(arch_label("i686"), "x86");
        assert_eq!(arch_label("i386"), "x86");
        assert_eq!(arch_label("aarch64"), "ARM64");
        assert_eq!(arch_label("armv7l"), "ARM");
        assert_eq!(arch_label("riscv64"), "RISC-V64");
        // Unknown machines stay empty instead of echoing the raw string: the
        // chip is only rendered when this has a value.
        assert_eq!(arch_label("vax"), "");
    }

    #[test]
    fn linx_maps_to_its_own_logo() {
        // The deployment here reports `ID=Linx` and no ID_LIKE (verified on
        // 172.18.237.201).
        let text = "ARCH=x86_64\n@@OS@@\nPRETTY_NAME=\"Linx GNU/Linux 6.0.100 \
                    (buster)\"\nNAME=\"Linx GNU/Linux\"\nVERSION_ID=\"10\"\nID=Linx\n@@REL@@\n";
        let info = parse_probe(text);
        assert_eq!(info.arch, "x86_64");
        assert_eq!(info.machine, "x86_64");
        assert_eq!(info.distro, "linx");
        assert_eq!(info.distro_name, "Linx GNU/Linux 6.0.100 (buster)");
    }

    #[test]
    fn kylin_and_uos_are_recognised() {
        let kylin = parse_probe(
            "ARCH=aarch64\n@@OS@@\nNAME=\"Kylin Linux Advanced Server\"\nID=kylin\n@@REL@@\n",
        );
        assert_eq!(kylin.distro, "kylin");
        assert_eq!(kylin.arch, "ARM64");
        assert_eq!(kylin.distro_name, "Kylin Linux Advanced Server");

        let uos =
            parse_probe("ARCH=x86_64\n@@OS@@\nID=uos\nPRETTY_NAME=\"UnionTech OS 20\"\n@@REL@@\n");
        assert_eq!(uos.distro, "uos");
    }

    #[test]
    fn id_like_is_used_for_derivatives() {
        let info = parse_probe(
            "ARCH=x86_64\n@@OS@@\nPRETTY_NAME=\"EndeavourOS\"\nID=endeavouros\nID_LIKE=arch\n@@\
             REL@@\n",
        );
        assert_eq!(info.distro, "endeavouros");

        // An unknown derivative that only says `ID_LIKE=debian` gets Debian's.
        let info = parse_probe("ARCH=x86_64\n@@OS@@\nID=somebox\nID_LIKE=\"debian\"\n@@REL@@\n");
        assert_eq!(info.distro, "debian");
    }

    #[test]
    fn legacy_release_file_is_scanned_for_keywords() {
        // Pre-systemd image: no os-release at all, only /etc/redhat-release.
        let text =
            "ARCH=x86_64\n@@OS@@\n@@REL@@\nFILE=/etc/redhat-release\nCentOS release 6.10 (Final)\n";
        let info = parse_probe(text);
        assert_eq!(info.distro, "centos");
        assert_eq!(info.distro_name, "CentOS release 6.10 (Final)");
    }

    #[test]
    fn unknown_distribution_falls_back_to_tux() {
        let info = parse_probe("ARCH=x86_64\n@@OS@@\nID=mysteryos\nNAME=\"Mystery OS\"\n@@REL@@\n");
        assert_eq!(info.distro, "tux");
        assert_eq!(info.distro_name, "Mystery OS");
    }

    #[test]
    fn a_login_banner_before_the_marker_is_ignored() {
        // Some hosts print a motd on the exec channel; `@@BEGIN@@` is what
        // keeps it out of the parse.
        let text = "Welcome to the \
                    machine\nARCH=wrong\n@@BEGIN@@\nARCH=armv7l\n@@OS@@\nID=debian\n@@REL@@\n";
        let info = parse_probe(text);
        assert_eq!(info.machine, "armv7l");
        assert_eq!(info.arch, "ARM");
        assert_eq!(info.distro, "debian");
    }

    #[test]
    fn quoted_values_are_unwrapped() {
        let fields = parse_os_release("A=\"x y\"\nB='z'\nC=plain\n# comment\n");
        assert_eq!(fields.get("A").map(String::as_str), Some("x y"));
        assert_eq!(fields.get("B").map(String::as_str), Some("z"));
        assert_eq!(fields.get("C").map(String::as_str), Some("plain"));
        assert!(!fields.contains_key("# comment"));
    }

    #[test]
    fn empty_output_is_a_valid_empty_answer() {
        let info = parse_probe("");
        assert!(info.arch.is_empty());
        assert_eq!(info.distro, FALLBACK_ICON);
    }

    #[test]
    fn native_windows_powershell_probe_sets_icon_arch_and_name() {
        let text = "@@BEGIN@@\nSYS=Windows\nARCH=AMD64\n@@OS@@\nWIN_NAME=Microsoft Windows 11 \
                    Pro\nWIN_VER=10.0.26100\n@@REL@@\n";
        let info = parse_probe(text);
        assert_eq!(info.distro, "win11");
        assert_eq!(info.arch, "x86_64");
        assert_eq!(info.distro_name, "Microsoft Windows 11 Pro (10.0.26100)");
    }

    /// 已知坑 122: macOS has no `/etc/os-release` and no legacy `*-release`
    /// file, so scanning those two sources can only ever answer "Tux". The
    /// kernel name (`uname -s`) plus `sw_vers` are what identify a Mac.
    #[test]
    fn macos_is_recognised_from_the_kernel_name() {
        let text =
            "SYS=Darwin\nARCH=arm64\n@@OS@@\nMACOS_NAME=macOS\nMACOS_VERSION=14.5\n@@REL@@\n";
        let info = parse_probe(text);
        assert_eq!(info.machine, "arm64");
        assert_eq!(info.arch, "ARM64");
        assert_eq!(info.distro, "macos");
        assert_eq!(info.distro_name, "macOS 14.5");
    }

    /// The same host with no `sw_vers` output (a stripped-down sshd still has
    /// `uname`) must keep its icon and still get a readable name.
    #[test]
    fn macos_without_sw_vers_still_gets_its_icon_and_a_name() {
        let info = parse_probe("SYS=Darwin\nARCH=x86_64\n@@OS@@\n@@REL@@\n");
        assert_eq!(info.distro, "macos");
        assert_eq!(info.distro_name, "macOS");
    }

    /// A Windows sshd (Cygwin / MSYS / OpenSSH for Windows) has the same two
    /// empty sources; the kernel name decides.
    #[test]
    fn non_unix_kernel_names_pick_the_windows_icon() {
        for kernel in ["CYGWIN_NT-10.0", "MSYS_NT-10.0-19045", "MINGW64_NT-10.0"] {
            let info = parse_probe(&format!("SYS={kernel}\nARCH=x86_64\n@@OS@@\n@@REL@@\n"));
            assert_eq!(info.distro, "win11", "kernel {kernel}");
        }
    }

    /// The kernel name must never override a real `os-release`: Linux targets
    /// (the overwhelming majority) answer `Linux` there.
    #[test]
    fn a_linux_kernel_name_leaves_the_os_release_answer_alone() {
        let info = parse_probe("SYS=Linux\nARCH=x86_64\n@@OS@@\nID=debian\n@@REL@@\n");
        assert_eq!(info.distro, "debian");
    }

    /// The probe script must stay a single line of POSIX sh that no shell can
    /// mis-split, and must end with the legacy loop (otherwise a quoted heredoc
    /// in a future edit could swallow it).
    #[test]
    fn probe_script_is_one_line_and_has_all_markers() {
        assert!(!PROBE_CMD.contains('\n'));
        for marker in [
            "@@BEGIN@@",
            "@@OS@@",
            "@@REL@@",
            "uname -m",
            "uname -s",
            "sw_vers",
            "/etc/os-release",
        ] {
            assert!(PROBE_CMD.contains(marker), "missing {marker}");
        }
    }
}
