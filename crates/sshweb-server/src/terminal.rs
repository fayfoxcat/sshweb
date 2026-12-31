//! Terminal driver, which communicates with a shell subprocess through PTY.

#![allow(unsafe_code)]

cfg_if::cfg_if! {
    if #[cfg(unix)] {
        mod unix;
        pub use unix::Terminal;
    } else {
        // sshweb-server targets Linux (WSL) only; the old Windows ConPTY driver
        // was removed along with the `conpty` dependency.
        compile_error!("unsupported platform for terminal driver");
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::Terminal;

    static PTY_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn winsize() -> Result<()> {
        let _guard = PTY_TEST_LOCK.lock().await;
        let shell = if cfg!(unix) { "/bin/sh" } else { "cmd.exe" };
        let mut terminal = Terminal::new(shell, None, None).await?;
        assert_eq!(terminal.get_winsize()?, (0, 0));
        terminal.set_winsize(120, 72)?;
        assert_eq!(terminal.get_winsize()?, (120, 72));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropped_terminal_while_reading_leaks_no_ptmx_fds() -> Result<()> {
        use tokio::io::AsyncReadExt;

        let _guard = PTY_TEST_LOCK.lock().await;

        fn count_ptmx_fds() -> usize {
            std::fs::read_dir("/proc/self/fd")
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| {
                            std::fs::read_link(e.path())
                                .map(|p| p.to_string_lossy().contains("/dev/ptmx"))
                                .unwrap_or(false)
                        })
                        .count()
                })
                .unwrap_or(0)
        }

        let before = count_ptmx_fds();
        for _ in 0..8 {
            let mut term = Terminal::new("/bin/sh", None, None).await?;
            // Single AsyncFd<OwnedFd> must hold exactly 1 `/dev/ptmx` fd (not
            // 2).
            assert_eq!(count_ptmx_fds() - before, 1);
            let mut buf = [0u8; 256];
            // Simulate `shell_task` dropping `term` right after a cancelled
            // `term.read()`.
            tokio::select! {
                _ = term.read(&mut buf) => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            }
            drop(term);
            // Immediate close upon drop — zero lingering `/dev/ptmx` fds.
            assert_eq!(count_ptmx_fds(), before);
        }
        let after = count_ptmx_fds();
        assert_eq!(
            after,
            before,
            "leaked {} /dev/ptmx file descriptors after dropping terminals",
            after.saturating_sub(before)
        );
        Ok(())
    }
}
