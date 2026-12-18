use std::convert::Infallible;
use std::env;
use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, RawFd};
use std::pin::Pin;
use std::task::{Context, Poll};

use anyhow::Result;
use close_fds::CloseFdsBuilder;
use nix::errno::Errno;
use nix::libc::{login_tty, TIOCSWINSZ};
use nix::pty::{self, Winsize};
use nix::sys::signal::{kill, Signal::SIGKILL};
use nix::sys::wait::waitpid;
use nix::unistd::{execvpe, fork, ForkResult, Pid};
use pin_project::{pin_project, pinned_drop};
use tokio::fs::File;
use tokio::io::{self, AsyncRead, AsyncWrite};
use tracing::{instrument, trace};

/// An object that stores the state for a terminal session.
#[pin_project(PinnedDrop)]
pub struct Terminal {
    child: Pid,
    #[pin]
    master_read: File,
    #[pin]
    master_write: File,
}

impl Terminal {
    /// Create a new terminal, with attached PTY.
    ///
    /// `locale` is the `(variable, value)` the shell should be started with so
    /// that its environment selects a UTF-8 locale (已知坑 97), or `None` to
    /// leave the inherited environment alone. It is resolved by the caller, in
    /// the parent process — see `utils::local_shell_locale_fix`.
    #[instrument]
    pub async fn new(
        shell: &str,
        cwd: Option<&str>,
        locale: Option<(&'static str, &str)>,
    ) -> Result<Terminal> {
        let result = pty::openpty(None, None)?;

        // Logged in the parent: the child must not allocate or take the env
        // lock beyond the `set_var` calls it has always made (已知坑 97).
        if let Some((name, value)) = locale {
            tracing::debug!(%name, %value, "forcing a UTF-8 locale for the local shell");
        }

        // Clone the master fd BEFORE `fork` so a `try_clone` failure can never
        // leak an already-forked child shell process (the child closes all fds
        // >= 3 via `closefrom(3)` right after `login_tty`).
        let master_read = File::from(std::fs::File::from(result.master));
        let master_write = master_read.try_clone().await?;

        // The slave file descriptor was created by openpty() and is forked
        // here.
        let child = Self::fork_child(shell, None, cwd, result.slave.as_raw_fd(), locale)?;

        trace!(%child, "creating new terminal");

        Ok(Self {
            child,
            master_read,
            master_write,
        })
    }

    /// Create a new PTY running `/bin/sh -c <command>` (e.g. `docker exec
    /// -it`).
    #[instrument(skip(command))]
    pub async fn new_command(
        command: &str,
        locale: Option<(&'static str, &str)>,
    ) -> Result<Terminal> {
        let result = pty::openpty(None, None)?;
        let master_read = File::from(std::fs::File::from(result.master));
        let master_write = master_read.try_clone().await?;
        let child = Self::fork_child(
            "/bin/sh",
            Some(command),
            None,
            result.slave.as_raw_fd(),
            locale,
        )?;
        trace!(%child, "creating new command terminal");
        Ok(Self {
            child,
            master_read,
            master_write,
        })
    }

    /// The PID of the forked child process (the shell). Used to read the
    /// shell's live working directory via `/proc/<pid>/cwd` — exact and with
    /// no terminal echo (unlike injecting a `pwd` command).
    pub fn pid(&self) -> i32 {
        self.child.as_raw()
    }

    /// Entry point for the child process, which spawns a shell or command.
    fn fork_child(
        shell: &str,
        command: Option<&str>,
        cwd: Option<&str>,
        slave_port: RawFd,
        locale: Option<(&'static str, &str)>,
    ) -> Result<Pid> {
        // Pre-allocate every CString and the full child `envp` in the parent
        // BEFORE `fork()` so the child performs zero heap allocations and never
        // acquires std's global environment lock in a multi-threaded process.
        let shell = CString::new(shell.to_owned())?;
        let command = match command {
            Some(cmd) => Some(CString::new(cmd.to_owned())?),
            None => None,
        };
        let cwd = match cwd {
            Some(dir) if !dir.is_empty() => Some(CString::new(dir)?),
            _ => None,
        };
        let mut env_map: Vec<(String, String)> = env::vars()
            .filter(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "TERM" | "COLORTERM" | "TERM_PROGRAM" | "TERM_PROGRAM_VERSION"
                ) && locale.is_none_or(|(lk, _)| k != lk)
            })
            .collect();
        env_map.push(("TERM".into(), "xterm-256color".into()));
        env_map.push(("COLORTERM".into(), "truecolor".into()));
        env_map.push(("TERM_PROGRAM".into(), "sshweb".into()));
        if let Some((name, value)) = locale {
            env_map.push((name.into(), value.into()));
        }
        let env_cstrings: Vec<CString> = env_map
            .into_iter()
            .filter_map(|(k, v)| CString::new(format!("{k}={v}")).ok())
            .collect();
        let env_refs: Vec<&CStr> = env_cstrings.iter().map(CString::as_c_str).collect();

        // Safety: child branch only calls async-signal-safe syscalls
        // (`login_tty`, `closefrom`, `chdir`, `execvpe`, `_exit`).
        match unsafe { fork() }? {
            ForkResult::Parent { child } => Ok(child),
            ForkResult::Child => match Self::execv_child(
                &shell,
                command.as_deref(),
                cwd.as_deref(),
                slave_port,
                &env_refs,
            ) {
                Ok(infallible) => match infallible {},
                Err(_) => unsafe { nix::libc::_exit(1) },
            },
        }
    }

    fn execv_child(
        shell: &CStr,
        command: Option<&CStr>,
        cwd: Option<&CStr>,
        slave_port: RawFd,
        envp: &[&CStr],
    ) -> Result<Infallible, Errno> {
        // Safety: The slave file descriptor was created by openpty().
        Errno::result(unsafe { login_tty(slave_port) })?;
        // Safety: This is called immediately before an execvpe(), and there are
        // no other threads in this process to interact with its file descriptor
        // table.
        unsafe { CloseFdsBuilder::new().closefrom(3) };

        // Change to the requested working directory before starting the shell.
        if let Some(cwd) = cwd {
            Errno::result(unsafe { nix::libc::chdir(cwd.as_ptr()) })?;
        }

        if let Some(cmd) = command {
            return execvpe(shell, &[shell, c"-c", cmd], envp);
        }

        // Start the process as a *login* shell (`-l`), so `/etc/profile` and
        // `/etc/profile.d/*.sh` are read (已知坑 76/78). Locale override
        // (已知坑
        // 97) and terminal env vars are already baked into `envp`.
        execvpe(shell, &[shell, c"-l"], envp)
    }

    /// Get the window size of the TTY. Only used by unit tests (production
    /// resizing only ever sets the size), so it stays out of the shipped crate.
    #[cfg(test)]
    pub fn get_winsize(&self) -> Result<(u16, u16)> {
        use nix::libc::TIOCGWINSZ;
        nix::ioctl_read_bad!(ioctl_get_winsize, TIOCGWINSZ, Winsize);
        let mut winsize = make_winsize(0, 0);
        // Safety: The master file descriptor was created by openpty().
        unsafe { ioctl_get_winsize(self.master_read.as_raw_fd(), &mut winsize) }?;
        Ok((winsize.ws_row, winsize.ws_col))
    }

    /// Set the window size of the TTY.
    pub fn set_winsize(&mut self, rows: u16, cols: u16) -> Result<()> {
        nix::ioctl_write_ptr_bad!(ioctl_set_winsize, TIOCSWINSZ, Winsize);
        let winsize = make_winsize(rows, cols);
        // Safety: The master file descriptor was created by openpty().
        unsafe { ioctl_set_winsize(self.master_read.as_raw_fd(), &winsize) }?;
        Ok(())
    }
}

// Redirect terminal reads to the read file object.
impl AsyncRead for Terminal {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.project().master_read.poll_read(cx, buf)
    }
}

// Redirect terminal writes to the write file object.
impl AsyncWrite for Terminal {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.project().master_write.poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().master_write.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().master_write.poll_shutdown(cx)
    }
}

#[pinned_drop]
impl PinnedDrop for Terminal {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        let child = *this.child;
        trace!(%child, "dropping terminal");

        // Kill the child's entire process group (created by `login_tty`) so
        // grandchildren don't survive as orphans, plus the child PID directly.
        kill(Pid::from_raw(-child.as_raw()), SIGKILL).ok();
        kill(child, SIGKILL).ok();

        // Reap the zombie process in a background thread.
        std::thread::spawn(move || {
            waitpid(child, None).ok();
        });
    }
}

fn make_winsize(rows: u16, cols: u16) -> Winsize {
    Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0, // ignored
        ws_ypixel: 0, // ignored
    }
}
