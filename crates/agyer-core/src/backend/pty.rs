use std::io::{ErrorKind, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use tokio::sync::mpsc;

use crate::backend::{BackendError, PtyControl, PtyHandle, Result};

const PTY_READ_BUF_SIZE: usize = 8192;
const PTY_OUTPUT_CHANNEL_CAPACITY: usize = 512;

/// Native PTY controller backed by `portable-pty`, with clean zombie-free child reaping
/// and macOS/POSIX `tcgetpgrp` foreground-process detection.
pub(crate) struct NativePtyControl {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    alive: Arc<AtomicBool>,
    child_pid: Option<libc::pid_t>,
}

impl NativePtyControl {
    fn kill_internal(&self) -> Result<()> {
        let was_alive = self.alive.swap(false, Ordering::SeqCst);
        if !was_alive {
            return Ok(());
        }

        // First signal the child's own process group politely so interactive shells & child jobs clean up.
        // Never signal our own process group (e.g. if the child has not yet called setsid()).
        #[cfg(unix)]
        if let Some(pid) = self.child_pid {
            unsafe {
                let my_pgid = libc::getpgrp();
                let pgid = libc::getpgid(pid);
                if pgid > 0 && pgid != my_pgid {
                    let _ = libc::kill(-pgid, libc::SIGHUP);
                }
            }
        }

        if let Ok(mut killer) = self.killer.lock() {
            let _ = killer.kill();
        }
        Ok(())
    }
}

impl PtyControl for NativePtyControl {
    fn write(&self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| BackendError::PtyError("PTY writer mutex poisoned".into()))?;
        writer
            .write_all(data)
            .map_err(|e| BackendError::PtyError(format!("PTY write failed: {e}")))?;
        writer
            .flush()
            .map_err(|e| BackendError::PtyError(format!("PTY flush failed: {e}")))?;
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let size = PtySize {
            rows: rows.max(1),
            cols: cols.max(1),
            pixel_width: 0,
            pixel_height: 0,
        };
        let master = self
            .master
            .lock()
            .map_err(|_| BackendError::PtyError("PTY master mutex poisoned".into()))?;
        master
            .resize(size)
            .map_err(|e| BackendError::PtyError(format!("PTY resize failed: {e}")))
    }

    fn kill(&self) -> Result<()> {
        self.kill_internal()
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn has_foreground_process(&self) -> bool {
        if !self.is_alive() {
            return false;
        }

        #[cfg(unix)]
        {
            let Some(shell_pid) = self.child_pid else {
                return false;
            };
            let Ok(master) = self.master.lock() else {
                return false;
            };
            let Some(fd) = master.as_raw_fd() else {
                return false;
            };
            let fg_pgid = unsafe { libc::tcgetpgrp(fd) };
            if fg_pgid <= 0 {
                return false;
            }
            let shell_pgid = unsafe {
                let pg = libc::getpgid(shell_pid);
                if pg > 0 {
                    pg
                } else {
                    shell_pid
                }
            };
            fg_pgid != shell_pgid
        }

        #[cfg(not(unix))]
        {
            false
        }
    }
}

impl Drop for NativePtyControl {
    fn drop(&mut self) {
        let _ = self.kill_internal();
    }
}

/// Spawns `cmd` inside a native PTY and returns a `PtyHandle` with async output streaming
/// and automatic background child reaping (no zombies).
pub(crate) fn spawn_pty_command(
    cmd: CommandBuilder,
    cols: u16,
    rows: u16,
) -> Result<PtyHandle> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: rows.max(1),
            cols: cols.max(1),
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| BackendError::PtyError(format!("failed to open PTY: {e}")))?;

    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| BackendError::PtyError(format!("failed to spawn PTY command: {e}")))?;

    // CRITICAL: drop slave side in parent immediately so master receives EOF when child exits.
    drop(pair.slave);

    let child_pid = child.process_id().map(|p| p as libc::pid_t);
    let killer = child.clone_killer();
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| BackendError::PtyError(format!("failed to clone PTY reader: {e}")))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|e| BackendError::PtyError(format!("failed to take PTY writer: {e}")))?;

    let alive = Arc::new(AtomicBool::new(true));
    let (output_tx, output_rx) = mpsc::channel(PTY_OUTPUT_CHANNEL_CAPACITY);

    // Background reaper guarantees the child is always wait()'d cleanly with zero zombies.
    let reaper_alive = Arc::clone(&alive);
    std::thread::Builder::new()
        .name("agyer-pty-reaper".to_string())
        .spawn(move || {
            let status = child.wait();
            reaper_alive.store(false, Ordering::SeqCst);
            tracing::debug!(?status, "PTY child exited and reaped");
        })
        .map_err(|e| BackendError::PtyError(format!("failed to spawn PTY reaper thread: {e}")))?;

    // Background reader streams PTY output chunks to the async channel without blocking UI.
    std::thread::Builder::new()
        .name("agyer-pty-reader".to_string())
        .spawn(move || {
            let mut buf = [0u8; PTY_READ_BUF_SIZE];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if output_tx.blocking_send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => {
                        tracing::debug!(%err, "PTY reader ended");
                        break;
                    }
                }
            }
        })
        .map_err(|e| BackendError::PtyError(format!("failed to spawn PTY reader thread: {e}")))?;

    let control = Arc::new(NativePtyControl {
        master: Mutex::new(pair.master),
        writer: Mutex::new(writer),
        killer: Mutex::new(killer),
        alive,
        child_pid,
    });

    Ok(PtyHandle { output_rx, control })
}
