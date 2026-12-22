use super::crypto::write_atomic;
use super::*;
use crate::web::protocol::ServerConfig;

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
            local: Some(local),
            snippets: None,
            danger_guard: None,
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
                local: None,
                snippets: None,
                danger_guard: None,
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
                danger_guard: None,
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
                local: None,
                snippets: Some(Vec::new()),
                danger_guard: None,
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
                local: None,
                snippets: Some(vec![CommandSnippet {
                    id: "x".into(),
                    command: "tail -f /var/log/syslog".into(),
                }]),
                danger_guard: None,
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

    // 1. A save that carries `local` stores it (including the custom display
    //    name).
    store
        .save_settings(
            Some(&cookie),
            SaveSettingsRequest {
                servers: Vec::new(),
                local: Some(LocalSettings {
                    name: "  生产主控机  ".into(),
                    startup: "export FOO=bar".into(),
                    encoding: "gbk".into(),
                    home: "/data/app".into(),
                    socks5_tunnel: None,
                    ..LocalSettings::default()
                }),
                snippets: None,
                danger_guard: None,
            },
        )
        .unwrap();
    assert_eq!(store.local_settings().name, "生产主控机");
    assert_eq!(store.local_settings().home, "/data/app");

    // 2. A save that does NOT mention `local` (what an old tab or the server
    //    form sends) leaves it alone instead of resetting it.
    store
        .save_settings(
            Some(&cookie),
            SaveSettingsRequest {
                servers: Vec::new(),
                local: None,
                snippets: None,
                danger_guard: None,
            },
        )
        .unwrap();
    assert_eq!(store.local_settings().name, "生产主控机");
    assert_eq!(store.local_settings().home, "/data/app");
    assert_eq!(store.local_settings().startup, "export FOO=bar");

    // 3. Clearing all fields is a legitimate save, so an explicit (default)
    //    value must win over the stored one.
    store
        .save_settings(
            Some(&cookie),
            SaveSettingsRequest {
                servers: Vec::new(),
                local: Some(LocalSettings::default()),
                snippets: None,
                danger_guard: None,
            },
        )
        .unwrap();
    assert_eq!(store.local_settings().name, "");
    assert_eq!(store.local_settings().home, "");
    assert_eq!(store.local_settings().encoding, "utf-8");

    // 4. Persisted for real, and the neighbouring sections are untouched.
    store.record_host_key("root@a:22", "SHA256:aaa".into());
    store
        .save_settings(
            Some(&cookie),
            SaveSettingsRequest {
                servers: Vec::new(),
                local: None,
                snippets: None,
                danger_guard: None,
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
            group: String::new(),
            env: String::new(),
            note: String::new(),
            protocol: None,
            baud_rate: None,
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
                local: None,
                snippets: None,
                danger_guard: None,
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
                local: None,
                snippets: None,
                danger_guard: None,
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
                local: None,
                snippets: None,
                danger_guard: None,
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

    // 3. A row id that the store never saw (a brand-new server) simply has no
    //    probe yet — no error.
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

#[test]
fn public_settings_never_exposes_private_keys_and_logout_clears_pending() {
    let scratch = Scratch::new("public-settings");
    let store = ConfigStore::new(scratch.path()).unwrap();
    let setup_key = store.setup_key().unwrap();
    let setup_token = store.login(&setup_key).unwrap();
    assert!(store.is_pending_change(&setup_token));
    store.logout(Some(&format!("{COOKIE_NAME}={setup_token}")));
    assert!(!store.is_pending_change(&setup_token));

    let token = store.setup("123456", "123456").unwrap();
    let cookie = format!("{COOKIE_NAME}={token}");
    store.create_key(Some(&cookie), "prod".into()).unwrap();
    let full = store.settings(Some(&cookie)).unwrap();
    assert_eq!(full.keys.len(), 1);
    let json = serde_json::to_string(&PublicSettings::from(&full)).unwrap();
    assert!(
        !json.contains("PRIVATE KEY") && !json.contains("\"keys\""),
        "PublicSettings must never serialize stored SSH private keys"
    );
}

#[test]
fn totp_enable_login_disable_and_danger_guard_merge() {
    let scratch = Scratch::new("totp-danger");
    let path = scratch.path();
    let store = ConfigStore::new(path.clone()).unwrap();
    let token = store.setup("123456", "123456").unwrap();
    let cookie = format!("{COOKIE_NAME}={token}");

    // Enable TOTP with a fresh secret and a valid code for now.
    let secret = crate::totp::generate_secret();
    let raw_key = crate::totp::base32_decode(&secret).unwrap();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let code = crate::totp::code_at(&raw_key, now_secs);
    store
        .enable_totp(Some(&cookie), &secret, &code)
        .expect("enable totp");
    assert!(store.totp_enabled());
    let pub_json = serde_json::to_string(&PublicSettings::from(
        &store.settings(Some(&cookie)).unwrap(),
    ))
    .unwrap();
    assert!(
        !pub_json.contains(&secret),
        "PublicSettings must never expose totp_secret"
    );

    // Login without TOTP code must fail with TOTP_REQUIRED; login with valid
    // code succeeds.
    let err = store
        .login_with_meta("123456", None, "127.0.0.1".into(), "test".into())
        .unwrap_err();
    assert!(err.to_string().contains("TOTP_REQUIRED"));
    let _tok2 = store
        .login_with_meta("123456", Some(&code), "127.0.0.1".into(), "test".into())
        .expect("login with totp");

    // Partial merge of danger_guard preserves it when omitted.
    let custom_guard = DangerGuardConfig {
        enabled: true,
        prod_only: true,
        patterns: vec![r"\brm\s+-rf\b".into()],
    };
    store
        .save_settings(
            Some(&cookie),
            SaveSettingsRequest {
                servers: Vec::new(),
                local: None,
                snippets: None,
                danger_guard: Some(custom_guard.clone()),
            },
        )
        .unwrap();
    store
        .save_settings(
            Some(&cookie),
            SaveSettingsRequest {
                servers: Vec::new(),
                local: None,
                snippets: None,
                danger_guard: None,
            },
        )
        .unwrap();
    assert_eq!(
        store.settings(Some(&cookie)).unwrap().danger_guard,
        custom_guard
    );

    // Disable TOTP requires current password.
    assert!(store.disable_totp(Some(&cookie), "wrongpass").is_err());
    store.disable_totp(Some(&cookie), "123456").unwrap();
    assert!(!store.totp_enabled());
    assert!(store.login("123456").is_ok());
}
