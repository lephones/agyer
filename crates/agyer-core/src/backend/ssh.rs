use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use portable_pty::CommandBuilder;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::agy_cli::{
    build_clean_args, build_compact_args, build_list_args, parse_conversations_list,
    validate_clean_output, ConversationSummary,
};
use crate::backend::pty::spawn_pty_command;
use crate::backend::{BackendError, ConnectionStatus, HostBackend, HostId, PtyHandle, Result};
use crate::config::AppConfig;
use crate::fs_guard::{
    inspect_sample, is_ignored_dir_name, is_protected_agy_internal_path, mime_hint_for_path,
    sort_dir_entries, truncate_dir_entries, DirEntry, DirListing, FileContent, FileKind, FileMeta,
    DEFAULT_MAX_DIR_ENTRIES, SAMPLE_BYTES_LEN,
};
use crate::session_db::{
    build_remote_read_conversation_projects_command, parse_db_rows_output,
};
use crate::ssh_config::{
    build_check_control_args, build_interactive_ssh_args, build_multiplexed_exec_args,
    ensure_ssh_control_dir, shell_escape, shell_escape_remote_path,
};

const SYSTEM_SSH_BIN: &str = "/usr/bin/ssh";
const EXIT_NOT_FOUND: i32 = 44;
const EXIT_INVALID_PATH: i32 = 45;
const EXIT_PERMISSION_DENIED: i32 = 46;

const LIST_V1_PREFIX: &[u8] = b"AGYER_LIST_V1\0";
const LS_V1_PREFIX: &[u8] = b"AGYER_LS_V1\n";
const STAT_V1_PREFIX: &str = "AGYER_STAT_V1 ";
const READ_V1_PREFIX: &str = "AGYER_READ_V1 ";
const DETECT_AGY_V1_PREFIX: &str = "AGYER_BIN_V1:";

/// Remote SSH backend backed by system OpenSSH ControlMaster multiplexing (GEMINI.md §4.3).
#[derive(Debug, Clone)]
pub struct SshBackend {
    host_id: HostId,
    target: String,
    config: AppConfig,
    status: Arc<RwLock<ConnectionStatus>>,
    cached_home: Arc<RwLock<Option<String>>>,
    cached_agy_bin: Arc<RwLock<Option<String>>>,
}

impl SshBackend {
    pub fn new(target: impl Into<String>, config: AppConfig) -> Self {
        let target = target.into();
        Self {
            host_id: HostId::Ssh(target.clone()),
            target,
            config,
            status: Arc::new(RwLock::new(ConnectionStatus::Disconnected(None))),
            cached_home: Arc::new(RwLock::new(None)),
            cached_agy_bin: Arc::new(RwLock::new(None)),
        }
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    fn ssh_binary() -> &'static str {
        if Path::new(SYSTEM_SSH_BIN).exists() {
            SYSTEM_SSH_BIN
        } else {
            "ssh"
        }
    }

    fn set_status(&self, new_status: ConnectionStatus) {
        if let Ok(mut guard) = self.status.write() {
            *guard = new_status;
        }
    }

    async fn exec_remote_raw(&self, remote_cmd: &str) -> Result<std::process::Output> {
        ensure_ssh_control_dir()?;
        let args = build_multiplexed_exec_args(&self.target, &self.config.ssh, remote_cmd);
        let output = Command::new(Self::ssh_binary())
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;

        if output.status.success() {
            self.set_status(ConnectionStatus::Connected);
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if is_ssh_disconnect_error(output.status.code(), &stderr) {
                self.set_status(ConnectionStatus::Disconnected(Some(stderr)));
            }
        }

        Ok(output)
    }

    async fn exec_remote_with_stdin(
        &self,
        remote_cmd: &str,
        stdin_bytes: &[u8],
    ) -> Result<std::process::Output> {
        ensure_ssh_control_dir()?;
        let args = build_multiplexed_exec_args(&self.target, &self.config.ssh, remote_cmd);
        let mut child = Command::new(Self::ssh_binary())
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stdin_bytes).await?;
            stdin.shutdown().await?;
        }

        let output = child.wait_with_output().await?;
        if output.status.success() {
            self.set_status(ConnectionStatus::Connected);
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if is_ssh_disconnect_error(output.status.code(), &stderr) {
                self.set_status(ConnectionStatus::Disconnected(Some(stderr)));
            }
        }
        Ok(output)
    }

    async fn detect_remote_agy_bin(&self) -> Option<String> {
        let cmd = build_remote_detect_agy_command();
        let output = self.exec_remote_raw(cmd).await.ok()?;
        if !output.status.success() {
            return None;
        }
        let detected = parse_remote_detect_agy_output(&output.stdout)?;
        if let Ok(mut guard) = self.cached_agy_bin.write() {
            *guard = Some(detected.clone());
        }
        Some(detected)
    }

    async fn run_remote_agy(&self, args: &[String]) -> Result<String> {
        let configured = self.config.agy_binary_for(&self.host_id).trim().to_string();
        let is_default_bare = configured.is_empty() || configured == "agy";

        let initial_bin = if is_default_bare {
            self.cached_agy_bin
                .read()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "agy".to_string())
        } else {
            configured
        };

        let remote_cmd = build_remote_agy_command(&initial_bin, args);
        let output = self.exec_remote_raw(&remote_cmd).await?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let first_err = map_ssh_agy_error(
            &self.host_id.display_label(),
            &self.target,
            &initial_bin,
            remote_cmd,
            output.status.code(),
            &stderr,
        );

        // If default `agy` was not found in non-interactive SSH PATH, run a single read-only
        // probe for common install paths / remote login shell PATH, cache it, and retry once.
        if is_default_bare && matches!(first_err, BackendError::AgyNotFound { .. }) {
            if let Some(detected_bin) = self.detect_remote_agy_bin().await {
                if detected_bin != initial_bin {
                    let retry_cmd = build_remote_agy_command(&detected_bin, args);
                    let retry_out = self.exec_remote_raw(&retry_cmd).await?;
                    if retry_out.status.success() {
                        return Ok(String::from_utf8_lossy(&retry_out.stdout).into_owned());
                    }
                    let retry_stderr = String::from_utf8_lossy(&retry_out.stderr).trim().to_string();
                    return Err(map_ssh_agy_error(
                        &self.host_id.display_label(),
                        &self.target,
                        &detected_bin,
                        retry_cmd,
                        retry_out.status.code(),
                        &retry_stderr,
                    ));
                }
            }
        }

        Err(first_err)
    }

    async fn spawn_ssh_pty_inner(
        &self,
        initial_cwd: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<PtyHandle> {
        ensure_ssh_control_dir()?;
        let args = build_interactive_ssh_args(&self.target, &self.config.ssh, initial_cwd);
        let mut cmd = CommandBuilder::new(Self::ssh_binary());
        for arg in args {
            cmd.arg(arg);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "agyer");
        if std::env::var_os("LANG").is_none() {
            cmd.env("LANG", "en_US.UTF-8");
        }

        tokio::task::spawn_blocking(move || spawn_pty_command(cmd, cols, rows))
            .await
            .map_err(|e| BackendError::PtyError(format!("spawn SSH PTY join error: {e}")))?
    }
}

#[async_trait]
impl HostBackend for SshBackend {
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    async fn status(&self) -> ConnectionStatus {
        self.status
            .read()
            .map(|g| g.clone())
            .unwrap_or(ConnectionStatus::Disconnected(None))
    }

    async fn check_connection(&self) -> Result<bool> {
        ensure_ssh_control_dir()?;
        let args = build_check_control_args(&self.target, &self.config.ssh);
        let output = Command::new(Self::ssh_binary())
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await?;

        if output.status.success() {
            self.set_status(ConnectionStatus::Connected);
            Ok(true)
        } else {
            let reason = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let reason_opt = if reason.is_empty() {
                None
            } else {
                Some(reason)
            };
            self.set_status(ConnectionStatus::Disconnected(reason_opt));
            Ok(false)
        }
    }

    async fn home_dir(&self) -> Result<String> {
        if let Ok(guard) = self.cached_home.read() {
            if let Some(home) = guard.as_ref() {
                return Ok(home.clone());
            }
        }

        let cmd = build_remote_home_command();
        let output = self.exec_remote_raw(cmd).await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(map_ssh_fs_error(
                "$HOME",
                cmd.to_string(),
                output.status.code(),
                &stderr,
            ));
        }

        let home = parse_remote_home_output(&output.stdout)?;
        if let Ok(mut guard) = self.cached_home.write() {
            *guard = Some(home.clone());
        }
        Ok(home)
    }

    async fn list_conversations(&self) -> Result<Vec<ConversationSummary>> {
        let args = build_list_args(0);
        let stdout = self.run_remote_agy(&args).await?;
        let mut items = parse_conversations_list(&stdout);
        items.sort_by(|a, b| {
            b.modified_at
                .cmp(&a.modified_at)
                .then_with(|| b.modified_display.cmp(&a.modified_display))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(items)
    }

    async fn list_conversations_limited(&self, limit: usize) -> Result<Vec<ConversationSummary>> {
        let mut items = self.list_conversations().await?;
        if limit > 0 {
            items.truncate(limit);
        }
        Ok(items)
    }

    async fn read_conversation_projects(&self) -> BTreeMap<String, Vec<String>> {
        let cmd = build_remote_read_conversation_projects_command();
        match self.exec_remote_raw(cmd).await {
            Ok(out) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                parse_db_rows_output(&stdout)
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                tracing::debug!(
                    host = %self.host_id,
                    code = ?out.status.code(),
                    stderr = %stderr.trim(),
                    "remote read-only conversation_summaries.db query failed"
                );
                BTreeMap::new()
            }
            Err(err) => {
                tracing::debug!(
                    host = %self.host_id,
                    error = %err,
                    "failed to query remote conversation_summaries.db"
                );
                BTreeMap::new()
            }
        }
    }

    async fn compact_conversation(&self, id: &str) -> Result<()> {
        let args = build_compact_args(id);
        let _ = self.run_remote_agy(&args).await?;
        Ok(())
    }

    async fn clean_conversation(&self, id: &str) -> Result<()> {
        let args = build_clean_args(id);
        let stdout = self.run_remote_agy(&args).await?;
        validate_clean_output(&stdout).map_err(BackendError::Other)?;
        Ok(())
    }

    async fn list_dir(&self, path: &str, max_entries: usize) -> Result<DirListing> {
        let remote_cmd = build_remote_list_dir_command(path);
        let output = self.exec_remote_raw(&remote_cmd).await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(map_ssh_fs_error(
                path,
                remote_cmd,
                output.status.code(),
                &stderr,
            ));
        }
        let cap = if max_entries == 0 {
            DEFAULT_MAX_DIR_ENTRIES
        } else {
            max_entries
        };
        parse_remote_list_output(path, &output.stdout, cap)
    }

    async fn stat_file(&self, path: &str) -> Result<FileMeta> {
        let remote_cmd = build_remote_stat_command(path);
        let output = self.exec_remote_raw(&remote_cmd).await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(map_ssh_fs_error(
                path,
                remote_cmd,
                output.status.code(),
                &stderr,
            ));
        }
        parse_remote_stat_output(path, &output.stdout)
    }

    async fn read_file_bytes(&self, path: &str, max_bytes: Option<u64>) -> Result<FileContent> {
        let remote_cmd = build_remote_read_command(path, max_bytes);
        let output = self.exec_remote_raw(&remote_cmd).await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(map_ssh_fs_error(
                path,
                remote_cmd,
                output.status.code(),
                &stderr,
            ));
        }
        parse_remote_read_output(path, &output.stdout, max_bytes)
    }

    async fn write_file_bytes(&self, path: &str, bytes: &[u8]) -> Result<FileMeta> {
        let home_opt = self.cached_home.read().ok().and_then(|g| g.clone());
        if is_protected_agy_internal_path(path, home_opt.as_deref()) {
            return Err(BackendError::PermissionDenied(format!(
                "禁止直接写入远端 agy 内部目录文件（仅限只读浏览）: {path}"
            )));
        }

        let remote_cmd = build_remote_write_file_command(path);
        let output = self.exec_remote_with_stdin(&remote_cmd, bytes).await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(map_ssh_fs_error(
                path,
                remote_cmd,
                output.status.code(),
                &stderr,
            ));
        }
        self.stat_file(path).await
    }

    async fn spawn_handshake_pty(&self, cols: u16, rows: u16) -> Result<PtyHandle> {
        self.set_status(ConnectionStatus::Connecting);
        self.spawn_ssh_pty_inner(None, cols, rows).await
    }

    async fn spawn_shell_pty(
        &self,
        initial_cwd: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<PtyHandle> {
        self.spawn_ssh_pty_inner(initial_cwd, cols, rows).await
    }
}

/// Pure remote command for reading `$HOME`.
pub fn build_remote_home_command() -> &'static str {
    "printf '%s\\n' \"$HOME\""
}

/// Builds a strict, non-intrusive remote `agy` command (GEMINI.md §4.3).
/// Never mutates remote profiles or injects shell environment wrappers.
pub fn build_remote_agy_command(agy_bin: &str, args: &[String]) -> String {
    let bin_trimmed = agy_bin.trim();
    let bin_token = if bin_trimmed.is_empty() || bin_trimmed == "agy" {
        "agy".to_string()
    } else {
        shell_escape_remote_path(bin_trimmed)
    };

    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(bin_token);
    for arg in args {
        parts.push(shell_escape(arg));
    }
    parts.join(" ")
}

/// Builds a strictly read-only remote command to locate `agy` when it is not in the
/// minimal non-interactive SSH `PATH` (checks standard user install locations and login shell).
pub fn build_remote_detect_agy_command() -> &'static str {
    concat!(
        "for p in ",
        "\"$HOME/.local/bin/agy\" ",
        "\"$HOME/.gemini/antigravity-cli/bin/agy\" ",
        "\"/usr/local/bin/agy\" ",
        "\"/opt/homebrew/bin/agy\"; do ",
        "if [ -x \"$p\" ] && [ ! -d \"$p\" ]; then printf 'AGYER_BIN_V1:%s\\n' \"$p\"; exit 0; fi; ",
        "done; ",
        "p=$(command -v agy 2>/dev/null || true); ",
        "if [ -n \"$p\" ] && [ -x \"$p\" ]; then printf 'AGYER_BIN_V1:%s\\n' \"$p\"; exit 0; fi; ",
        "sh_bin=\"${SHELL:-/bin/sh}\"; ",
        "p=$(\"$sh_bin\" -lc 'command -v agy' 2>/dev/null | tail -n 1 || true); ",
        "if [ -n \"$p\" ] && [ -x \"$p\" ]; then printf 'AGYER_BIN_V1:%s\\n' \"$p\"; exit 0; fi; ",
        "exit 1"
    )
}

pub fn parse_remote_detect_agy_output(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout);
    for line in text.lines().rev() {
        if let Some(rest) = line.trim().strip_prefix(DETECT_AGY_V1_PREFIX) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Builds a POSIX-safe read-only remote directory listing command.
/// Uses `python3` single-process `os.scandir` with NUL framing when available,
/// falling back cleanly to `LC_ALL=C ls -la` on minimal POSIX hosts.
pub fn build_remote_list_dir_command(path: &str) -> String {
    let escaped = shell_escape_remote_path(path);
    // Note: Python inline script intentionally avoids single quotes so it embeds cleanly inside POSIX '...'.
    let py_script = concat!(
        "import os,sys,stat\n",
        "p=sys.argv[1]\n",
        "o=sys.stdout.buffer\n",
        "o.write(b\"AGYER_LIST_V1\\0\")\n",
        "with os.scandir(p) as it:\n",
        " for e in it:\n",
        "  lk=e.is_symlink()\n",
        "  try:\n",
        "   st=e.stat(follow_symlinks=True)\n",
        "   d=stat.S_ISDIR(st.st_mode)\n",
        "   sz=0 if d else st.st_size\n",
        "   mt=int(st.st_mtime)\n",
        "  except OSError:\n",
        "   d=False;sz=0;mt=0\n",
        "  o.write((\"d\" if d else \"f\").encode()+b\"\\0\"+(\"1\" if lk else \"0\").encode()+b\"\\0\"+str(sz).encode()+b\"\\0\"+str(mt).encode()+b\"\\0\"+os.fsencode(e.name)+b\"\\0\")\n",
    );

    format!(
        "p={escaped}; \
         if [ ! -e \"$p\" ] && [ ! -L \"$p\" ]; then exit {EXIT_NOT_FOUND}; fi; \
         if [ ! -d \"$p\" ]; then exit {EXIT_INVALID_PATH}; fi; \
         if [ ! -r \"$p\" ]; then exit {EXIT_PERMISSION_DENIED}; fi; \
         if command -v python3 >/dev/null 2>&1; then \
           python3 -c '{py_script}' \"$p\"; \
         else \
           printf 'AGYER_LS_V1\\n'; LC_ALL=C ls -la -- \"$p\"; \
         fi"
    )
}

/// Builds a single-RTT remote `stat` + 8KB head sample command (cross-compatible with Linux GNU & BSD/macOS).
pub fn build_remote_stat_command(path: &str) -> String {
    let escaped = shell_escape_remote_path(path);
    let sample_len = SAMPLE_BYTES_LEN;
    let py_script = format!(
        concat!(
            "import os,sys,stat\n",
            "p=sys.argv[1]\n",
            "st=os.stat(p)\n",
            "o=sys.stdout.buffer\n",
            "if stat.S_ISDIR(st.st_mode):\n",
            " o.write(f\"AGYER_STAT_V1 d 0 {{int(st.st_mtime)}}\\n\".encode())\n",
            "else:\n",
            " o.write(f\"AGYER_STAT_V1 f {{st.st_size}} {{int(st.st_mtime)}}\\n\".encode())\n",
            " with open(p,\"rb\") as f:\n",
            "  o.write(f.read({sample_len}))\n",
        ),
        sample_len = sample_len
    );

    format!(
        "p={escaped}; \
         if [ ! -e \"$p\" ]; then exit {EXIT_NOT_FOUND}; fi; \
         if [ ! -r \"$p\" ]; then exit {EXIT_PERMISSION_DENIED}; fi; \
         if command -v python3 >/dev/null 2>&1; then \
           python3 -c '{py_script}' \"$p\"; \
         else \
           meta=$(stat -c '%s %Y' \"$p\" 2>/dev/null || stat -f '%z %m' \"$p\" 2>/dev/null || echo '0 0'); \
           if [ -d \"$p\" ]; then \
             set -- $meta; printf 'AGYER_STAT_V1 d 0 %s\\n' \"${{2:-0}}\"; \
           else \
             set -- $meta; printf 'AGYER_STAT_V1 f %s %s\\n' \"${{1:-0}}\" \"${{2:-0}}\"; \
             head -c {sample_len} -- \"$p\"; \
           fi; \
         fi"
    )
}

/// Builds a single-RTT remote file read command (full or head-limited to `max_bytes`), binary-safe.
pub fn build_remote_write_file_command(path: &str) -> String {
    let escaped = shell_escape_remote_path(path);
    format!(
        "target={escaped}; \
         case \"$target\" in \
           \"$HOME/.gemini/antigravity-cli\"|\"$HOME/.gemini/antigravity-cli/\"*|*\"/.gemini/antigravity-cli\"|*\"/.gemini/antigravity-cli/\"*) \
             echo 'refusing to write agy internal file' >&2; exit {EXIT_PERMISSION_DENIED} ;; \
         esac; \
         if [ -d \"$target\" ]; then echo 'target is a directory' >&2; exit {EXIT_INVALID_PATH}; fi; \
         cat > \"$target\""
    )
}

pub fn build_remote_read_command(path: &str, max_bytes: Option<u64>) -> String {
    let escaped = shell_escape_remote_path(path);
    let lim_arg = match max_bytes {
        Some(n) => n.to_string(),
        None => "-1".to_string(),
    };
    let py_script = concat!(
        "import os,sys\n",
        "p=sys.argv[1]\n",
        "lim=int(sys.argv[2])\n",
        "st=os.stat(p)\n",
        "o=sys.stdout.buffer\n",
        "o.write(f\"AGYER_READ_V1 {st.st_size} {int(st.st_mtime)}\\n\".encode())\n",
        "with open(p,\"rb\") as f:\n",
        " if lim<0:\n",
        "  while True:\n",
        "   b=f.read(65536)\n",
        "   if not b: break\n",
        "   o.write(b)\n",
        " else:\n",
        "  rem=lim\n",
        "  while rem>0:\n",
        "   b=f.read(min(65536,rem))\n",
        "   if not b: break\n",
        "   o.write(b); rem-=len(b)\n",
    );

    let fallback_read = match max_bytes {
        Some(n) => format!("head -c {n} -- \"$p\""),
        None => "cat -- \"$p\"".to_string(),
    };

    format!(
        "p={escaped}; \
         if [ ! -e \"$p\" ]; then exit {EXIT_NOT_FOUND}; fi; \
         if [ -d \"$p\" ]; then exit {EXIT_INVALID_PATH}; fi; \
         if [ ! -r \"$p\" ]; then exit {EXIT_PERMISSION_DENIED}; fi; \
         if command -v python3 >/dev/null 2>&1; then \
           python3 -c '{py_script}' \"$p\" {lim_arg}; \
         else \
           meta=$(stat -c '%s %Y' \"$p\" 2>/dev/null || stat -f '%z %m' \"$p\" 2>/dev/null || echo '0 0'); \
           set -- $meta; printf 'AGYER_READ_V1 %s %s\\n' \"${{1:-0}}\" \"${{2:-0}}\"; \
           {fallback_read}; \
         fi"
    )
}

/// Determines whether an SSH exit code / stderr indicates transport disconnection or auth failure.
pub fn is_ssh_disconnect_error(exit_code: Option<i32>, stderr: &str) -> bool {
    if exit_code == Some(255) {
        return true;
    }
    let lower = stderr.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "connection closed",
        "connection reset",
        "broken pipe",
        "control socket connect",
        "mux_client_request_session",
        "connection refused",
        "connection timed out",
        "operation timed out",
        "could not resolve hostname",
        "no route to host",
        "permission denied (",
        "host key verification failed",
        "packet_write_wait",
        "network is unreachable",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// Maps remote `agy` invocation failure into `SshDisconnected`, `AgyNotFound`, or `CommandFailed`.
pub fn map_ssh_agy_error(
    host_label: &str,
    target: &str,
    agy_bin: &str,
    command: String,
    exit_code: Option<i32>,
    stderr: &str,
) -> BackendError {
    if is_ssh_disconnect_error(exit_code, stderr) {
        return BackendError::SshDisconnected(if stderr.is_empty() {
            format!("SSH connection to {target} lost (exit {exit_code:?})")
        } else {
            stderr.to_string()
        });
    }

    let lower = stderr.to_ascii_lowercase();
    if exit_code == Some(127)
        || lower.contains("command not found")
        || lower.contains(": not found")
        || (lower.contains("no such file or directory") && stderr.contains(agy_bin))
    {
        return BackendError::AgyNotFound {
            host: host_label.to_string(),
            hint: format!(
                "远端主机 `{target}` 未找到 `{agy_bin}`（exit {exit_code:?}）。请确认远端已安装 agy 并位于默认 PATH，或在 ~/.config/agyer/config.toml 中添加:\n[hosts.{target}]\nagy_path = \"/path/to/agy\""
            ),
        };
    }

    BackendError::CommandFailed {
        command,
        exit_code,
        stderr: stderr.to_string(),
    }
}

/// Maps remote filesystem probe/read errors into structured `BackendError` variants.
pub fn map_ssh_fs_error(
    path: &str,
    command: String,
    exit_code: Option<i32>,
    stderr: &str,
) -> BackendError {
    match exit_code {
        Some(EXIT_NOT_FOUND) => BackendError::NotFound(path.to_string()),
        Some(EXIT_INVALID_PATH) => BackendError::InvalidPath(path.to_string()),
        Some(EXIT_PERMISSION_DENIED) => BackendError::PermissionDenied(path.to_string()),
        _ if is_ssh_disconnect_error(exit_code, stderr) => {
            BackendError::SshDisconnected(if stderr.is_empty() {
                format!("SSH connection dropped during remote operation (exit {exit_code:?})")
            } else {
                stderr.to_string()
            })
        }
        _ => BackendError::CommandFailed {
            command,
            exit_code,
            stderr: stderr.to_string(),
        },
    }
}

pub fn parse_remote_home_output(stdout: &[u8]) -> Result<String> {
    let raw = String::from_utf8_lossy(stdout);
    let home = raw
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if home.is_empty() {
        Err(BackendError::Other(
            "remote SSH host returned empty $HOME".to_string(),
        ))
    } else {
        Ok(home.to_string())
    }
}

/// Parses stdout from `build_remote_list_dir_command` (`AGYER_LIST_V1` NUL protocol or `AGYER_LS_V1` fallback).
pub fn parse_remote_list_output(
    dir_path: &str,
    stdout: &[u8],
    max_entries: usize,
) -> Result<DirListing> {
    let mut entries = if let Some(rest) = stdout.strip_prefix(LIST_V1_PREFIX) {
        parse_nul_list_entries(dir_path, rest)
    } else if let Some(rest) = stdout.strip_prefix(LS_V1_PREFIX) {
        parse_posix_ls_entries(dir_path, &String::from_utf8_lossy(rest))
    } else {
        return Err(BackendError::Other(
            "unexpected remote list_dir output format".to_string(),
        ));
    };

    sort_dir_entries(&mut entries);
    let (kept, total_count, truncated) = truncate_dir_entries(entries, max_entries);
    Ok(DirListing {
        dir_path: dir_path.to_string(),
        entries: kept,
        total_count,
        truncated,
    })
}

/// Parses stdout from `build_remote_stat_command` (`AGYER_STAT_V1 <d|f> <size> <mtime>\n<sample>`).
pub fn parse_remote_stat_output(path: &str, stdout: &[u8]) -> Result<FileMeta> {
    let Some(nl_idx) = stdout.iter().position(|&b| b == b'\n') else {
        return Err(BackendError::Other(
            "malformed remote stat output (missing header newline)".to_string(),
        ));
    };
    let header = std::str::from_utf8(&stdout[..nl_idx])
        .map_err(|_| BackendError::Other("non-UTF8 remote stat header".to_string()))?
        .trim_end_matches('\r');
    let rest = header
        .strip_prefix(STAT_V1_PREFIX)
        .ok_or_else(|| BackendError::Other(format!("unexpected remote stat header: {header}")))?;

    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() < 3 {
        return Err(BackendError::Other(format!(
            "incomplete remote stat header: {header}"
        )));
    }
    let is_dir = parts[0] == "d";
    let size_bytes = parts[1].parse::<u64>().unwrap_or(0);
    let modified_unix_secs = parts[2].parse::<i64>().ok();

    if is_dir {
        return Ok(FileMeta {
            path: path.to_string(),
            size_bytes: 0,
            modified_unix_secs,
            is_dir: true,
            kind: FileKind::Directory,
            mime_hint: Some("inode/directory".to_string()),
        });
    }

    let sample = &stdout[nl_idx + 1..];
    let kind = inspect_sample(path, sample);
    let mime_hint = mime_hint_for_path(path, kind);
    Ok(FileMeta {
        path: path.to_string(),
        size_bytes,
        modified_unix_secs,
        is_dir: false,
        kind,
        mime_hint,
    })
}

/// Parses stdout from `build_remote_read_command` (`AGYER_READ_V1 <total_size> <mtime>\n<bytes>`).
pub fn parse_remote_read_output(
    path: &str,
    stdout: &[u8],
    max_bytes: Option<u64>,
) -> Result<FileContent> {
    let Some(nl_idx) = stdout.iter().position(|&b| b == b'\n') else {
        return Err(BackendError::Other(
            "malformed remote read output (missing header newline)".to_string(),
        ));
    };
    let header = std::str::from_utf8(&stdout[..nl_idx])
        .map_err(|_| BackendError::Other("non-UTF8 remote read header".to_string()))?
        .trim_end_matches('\r');
    let rest = header
        .strip_prefix(READ_V1_PREFIX)
        .ok_or_else(|| BackendError::Other(format!("unexpected remote read header: {header}")))?;

    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() < 2 {
        return Err(BackendError::Other(format!(
            "incomplete remote read header: {header}"
        )));
    }
    let total_size_bytes = parts[0].parse::<u64>().unwrap_or(0);
    let modified_unix_secs = parts[1].parse::<i64>().ok();

    let raw_body = &stdout[nl_idx + 1..];
    let bytes = match max_bytes {
        Some(limit) if (raw_body.len() as u64) > limit => {
            raw_body[..(limit as usize).min(raw_body.len())].to_vec()
        }
        _ => raw_body.to_vec(),
    };
    let effective_total = total_size_bytes.max(bytes.len() as u64);
    let truncated = effective_total > bytes.len() as u64;

    let sample_end = bytes.len().min(SAMPLE_BYTES_LEN);
    let kind = inspect_sample(path, &bytes[..sample_end]);
    let mime_hint = mime_hint_for_path(path, kind);

    let meta = FileMeta {
        path: path.to_string(),
        size_bytes: effective_total,
        modified_unix_secs,
        is_dir: false,
        kind,
        mime_hint,
    };

    Ok(FileContent {
        path: path.to_string(),
        bytes,
        total_size_bytes: effective_total,
        truncated,
        meta,
    })
}

fn parse_nul_list_entries(dir_path: &str, payload: &[u8]) -> Vec<DirEntry> {
    let mut fields = payload.split(|&b| b == 0);
    let mut entries = Vec::new();
    while let Some(kind_b) = fields.next() {
        if kind_b.is_empty() {
            break;
        }
        let Some(link_b) = fields.next() else { break };
        let Some(size_b) = fields.next() else { break };
        let Some(mtime_b) = fields.next() else { break };
        let Some(name_b) = fields.next() else { break };

        let name = String::from_utf8_lossy(name_b).into_owned();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let is_dir = kind_b == b"d";
        let is_symlink = link_b == b"1";
        let size_bytes = std::str::from_utf8(size_b)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let modified_unix_secs = std::str::from_utf8(mtime_b)
            .ok()
            .and_then(|s| s.parse::<i64>().ok());

        let is_hidden = name.starts_with('.');
        let is_ignored = is_dir && is_ignored_dir_name(&name);
        let full_path = join_remote_path(dir_path, &name);

        entries.push(DirEntry {
            name,
            path: full_path,
            is_dir,
            is_symlink,
            is_hidden,
            is_ignored,
            size_bytes,
            modified_unix_secs,
        });
    }
    entries
}

fn parse_posix_ls_entries(dir_path: &str, text: &str) -> Vec<DirEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() || trimmed.starts_with("total ") {
            continue;
        }
        let mut iter = trimmed.split_whitespace();
        let Some(perms) = iter.next() else { continue };
        let first_char = perms.chars().next().unwrap_or('-');
        if !matches!(first_char, 'd' | '-' | 'l' | 'b' | 'c' | 'p' | 's') {
            continue;
        }
        let _links = iter.next();
        let _owner = iter.next();
        let _group = iter.next();
        let Some(size_str) = iter.next() else { continue };
        let _month = iter.next();
        let _day = iter.next();
        let Some(time_or_year) = iter.next() else {
            continue;
        };

        // Locate the start of the filename column immediately after the 8th token.
        let Some(name_start) = find_nth_field_offset(trimmed, 8, time_or_year) else {
            continue;
        };
        let raw_name = &trimmed[name_start..];
        let is_symlink = first_char == 'l';
        let name = if is_symlink {
            raw_name
                .split_once(" -> ")
                .map(|(n, _)| n)
                .unwrap_or(raw_name)
                .to_string()
        } else {
            raw_name.to_string()
        };

        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let is_dir = first_char == 'd';
        let size_bytes = if is_dir {
            0
        } else {
            size_str.parse::<u64>().unwrap_or(0)
        };
        let is_hidden = name.starts_with('.');
        let is_ignored = is_dir && is_ignored_dir_name(&name);

        entries.push(DirEntry {
            path: join_remote_path(dir_path, &name),
            name,
            is_dir,
            is_symlink,
            is_hidden,
            is_ignored,
            size_bytes,
            modified_unix_secs: None,
        });
    }
    entries
}

fn find_nth_field_offset(line: &str, field_index_zero_based: usize, _prev: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut field = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if field == field_index_zero_based {
            return if i < bytes.len() { Some(i) } else { None };
        }
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        field += 1;
    }
    None
}

fn join_remote_path(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", dir.trim_end_matches('/'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn remote_agy_command_is_strict_non_intrusive_and_escaped() {
        let args = build_list_args(0);
        let cmd = build_remote_agy_command("agy", &args);
        assert_eq!(
            cmd,
            "agy 'conversations' 'list' '--limit' '0' '--sort' 'age'"
        );
        // Must NEVER inject bashrc/zshrc or profile mutations
        assert!(!cmd.contains("bashrc"));
        assert!(!cmd.contains("zshrc"));
        assert!(!cmd.contains("source"));

        let custom = build_remote_agy_command(
            "~/.local/bin/my agy",
            &build_clean_args("abc'def;rm -rf /"),
        );
        assert_eq!(
            custom,
            "\"$HOME\"/'.local/bin/my agy' 'conversations' 'clean' '--yes' 'abc'\\''def;rm -rf /'"
        );
    }

    #[test]
    fn ssh_exit_code_and_disconnect_mapping() {
        assert!(is_ssh_disconnect_error(Some(255), ""));
        assert!(is_ssh_disconnect_error(
            Some(1),
            "Control socket connect(/tmp/cm): Connection refused"
        ));
        assert!(!is_ssh_disconnect_error(Some(127), "sh: agy: command not found"));

        let agy_missing = map_ssh_agy_error(
            "ssh:prod-gpu",
            "prod-gpu",
            "agy",
            "agy conversations list".into(),
            Some(127),
            "bash: line 1: agy: command not found",
        );
        assert!(matches!(agy_missing, BackendError::AgyNotFound { .. }));

        let disconnected = map_ssh_agy_error(
            "ssh:prod-gpu",
            "prod-gpu",
            "agy",
            "agy conversations list".into(),
            Some(255),
            "Connection closed by 10.0.0.8 port 22",
        );
        assert!(matches!(disconnected, BackendError::SshDisconnected(_)));

        assert!(matches!(
            map_ssh_fs_error("/missing", "cmd".into(), Some(EXIT_NOT_FOUND), ""),
            BackendError::NotFound(_)
        ));
        assert!(matches!(
            map_ssh_fs_error("/file", "cmd".into(), Some(EXIT_INVALID_PATH), ""),
            BackendError::InvalidPath(_)
        ));
        assert!(matches!(
            map_ssh_fs_error("/root", "cmd".into(), Some(EXIT_PERMISSION_DENIED), ""),
            BackendError::PermissionDenied(_)
        ));
        assert!(matches!(
            map_ssh_fs_error("/x", "cmd".into(), Some(255), "Broken pipe"),
            BackendError::SshDisconnected(_)
        ));
    }

    #[test]
    fn parse_remote_list_nul_and_ls_fallback_and_stat_and_read() {
        // NUL-framed AGYER_LIST_V1
        let mut payload = Vec::new();
        payload.extend_from_slice(LIST_V1_PREFIX);
        payload.extend_from_slice(b"d\x000\x000\x001700000000\x00src\x00");
        payload.extend_from_slice(b"d\x000\x000\x001700000000\x00target\x00");
        payload.extend_from_slice(
            "f\x000\x001234\x001700000001\x00my plan 'v1' 中文.md\x00".as_bytes(),
        );
        payload.extend_from_slice(b"f\x001\x0050\x001700000002\x00.env\x00");

        let listing = parse_remote_list_output("/srv/proj", &payload, 3).unwrap();
        assert_eq!(listing.total_count, 4);
        assert_eq!(listing.entries.len(), 3);
        assert!(listing.truncated);
        assert_eq!(listing.entries[0].name, "src");
        assert_eq!(listing.entries[0].path, "/srv/proj/src");
        assert_eq!(listing.entries[1].name, "target");
        assert!(listing.entries[1].is_ignored);
        assert_eq!(listing.entries[2].name, ".env");
        assert!(listing.entries[2].is_hidden);
        assert!(listing.entries[2].is_symlink);

        // POSIX ls -la fallback
        let ls_out = b"AGYER_LS_V1\ntotal 16\ndrwxr-xr-x 2 u g 4096 Nov 29 10:00 .\ndrwxr-xr-x 3 u g 4096 Nov 29 10:00 ..\ndrwxr-xr-x 2 u g 4096 Nov 29 10:00 node_modules\n-rw-r--r-- 1 u g 2048 Nov 29 10:00 file with space.rs\nlrwxrwxrwx 1 u g 10 Nov 29 10:00 link.md -> target.md\n";
        let ls_listing = parse_remote_list_output("/", ls_out, 100).unwrap();
        assert_eq!(ls_listing.total_count, 3);
        assert_eq!(ls_listing.entries[0].name, "node_modules");
        assert!(ls_listing.entries[0].is_ignored);
        assert_eq!(ls_listing.entries[0].path, "/node_modules");
        assert_eq!(ls_listing.entries[1].name, "file with space.rs");
        assert_eq!(ls_listing.entries[1].size_bytes, 2048);
        assert_eq!(ls_listing.entries[2].name, "link.md");
        assert!(ls_listing.entries[2].is_symlink);

        // stat_file parsing (binary & markdown)
        let stat_bin = b"AGYER_STAT_V1 f 99999 1700000100\n\x00\x01\x02bin";
        let meta_bin = parse_remote_stat_output("/srv/model.bin", stat_bin).unwrap();
        assert_eq!(meta_bin.kind, FileKind::Binary);
        assert_eq!(meta_bin.size_bytes, 99999);
        assert_eq!(meta_bin.modified_unix_secs, Some(1700000100));

        let stat_dir = b"AGYER_STAT_V1 d 0 1700000200\n";
        let meta_dir = parse_remote_stat_output("/srv/dir", stat_dir).unwrap();
        assert!(meta_dir.is_dir);
        assert_eq!(meta_dir.kind, FileKind::Directory);

        // read_file_bytes parsing (truncated & full)
        let read_head = b"AGYER_READ_V1 5000 1700000300\n# Heading\n";
        let content = parse_remote_read_output("/srv/plan.md", read_head, Some(10)).unwrap();
        assert!(content.truncated);
        assert_eq!(content.total_size_bytes, 5000);
        assert_eq!(content.bytes, b"# Heading\n");
        assert_eq!(content.meta.kind, FileKind::Markdown);

        assert_eq!(
            parse_remote_home_output(b"/home/ubuntu\n").unwrap(),
            "/home/ubuntu"
        );
    }

    #[test]
    fn remote_shell_scripts_execute_cleanly_via_local_sh_on_tricky_filenames() {
        // Pure local /bin/sh verification (no external SSH server needed) of the exact remote scripts.
        let dir = std::env::temp_dir().join(format!("agyer-ssh-script-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let tricky_name = "space 'quote' $HOME 中文.md";
        let tricky_file = dir.join(tricky_name);
        let content_bytes = b"# Hello from tricky file\n\xe4\xb8\xad\xe6\x96\x87\n";
        std::fs::write(&tricky_file, content_bytes).unwrap();
        let png_file = dir.join("img.png");
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        std::fs::write(&png_file, png_bytes).unwrap();

        // 1. Test list_dir script
        let list_cmd = build_remote_list_dir_command(dir.to_str().unwrap());
        let list_out = std::process::Command::new("/bin/sh")
            .args(["-c", &list_cmd])
            .output()
            .expect("run list_dir sh");
        assert!(list_out.status.success(), "stderr: {}", String::from_utf8_lossy(&list_out.stderr));
        let listing = parse_remote_list_output(dir.to_str().unwrap(), &list_out.stdout, 100).unwrap();
        assert!(listing.entries.iter().any(|e| e.name == tricky_name));
        assert!(listing.entries.iter().any(|e| e.name == "img.png"));

        // 2. Test stat_file script on tricky filename
        let stat_cmd = build_remote_stat_command(tricky_file.to_str().unwrap());
        let stat_out = std::process::Command::new("/bin/sh")
            .args(["-c", &stat_cmd])
            .output()
            .expect("run stat sh");
        assert!(stat_out.status.success());
        let meta = parse_remote_stat_output(tricky_file.to_str().unwrap(), &stat_out.stdout).unwrap();
        assert_eq!(meta.kind, FileKind::Markdown);
        assert_eq!(meta.size_bytes, content_bytes.len() as u64);

        // 3. Test read_file_bytes script (full binary PNG & truncated text)
        let read_png_cmd = build_remote_read_command(png_file.to_str().unwrap(), None);
        let read_png_out = std::process::Command::new("/bin/sh")
            .args(["-c", &read_png_cmd])
            .output()
            .expect("run read png sh");
        assert!(read_png_out.status.success());
        let png_content = parse_remote_read_output(png_file.to_str().unwrap(), &read_png_out.stdout, None).unwrap();
        assert_eq!(png_content.bytes, png_bytes);
        assert!(!png_content.truncated);
        assert_eq!(png_content.meta.kind, FileKind::Image);

        let read_head_cmd = build_remote_read_command(tricky_file.to_str().unwrap(), Some(7));
        let read_head_out = std::process::Command::new("/bin/sh")
            .args(["-c", &read_head_cmd])
            .output()
            .expect("run read head sh");
        assert!(read_head_out.status.success());
        let head_content = parse_remote_read_output(tricky_file.to_str().unwrap(), &read_head_out.stdout, Some(7)).unwrap();
        assert!(head_content.truncated);
        assert_eq!(head_content.bytes, b"# Hello");
        assert_eq!(head_content.total_size_bytes, content_bytes.len() as u64);

        // 4. Test missing path exit code 44
        let missing_cmd = build_remote_stat_command(dir.join("missing.rs").to_str().unwrap());
        let missing_out = std::process::Command::new("/bin/sh")
            .args(["-c", &missing_cmd])
            .output()
            .expect("run missing stat sh");
        assert_eq!(missing_out.status.code(), Some(EXIT_NOT_FOUND));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_detect_agy_parses_prefixed_output_and_finds_home_local_bin() {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(
            parse_remote_detect_agy_output(b"banner line\nAGYER_BIN_V1:/home/alice/.local/bin/agy\n"),
            Some("/home/alice/.local/bin/agy".to_string())
        );
        assert_eq!(parse_remote_detect_agy_output(b"no marker\n"), None);

        let fake_home = std::env::temp_dir().join(format!(
            "agyer-ssh-detect-home-{}",
            uuid::Uuid::new_v4()
        ));
        let local_bin = fake_home.join(".local").join("bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        let fake_agy = local_bin.join("agy");
        std::fs::write(&fake_agy, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = std::process::Command::new("/bin/sh")
            .env("HOME", &fake_home)
            .env("PATH", "/usr/bin:/bin")
            .args(["-c", build_remote_detect_agy_command()])
            .output()
            .expect("run detect command");
        assert!(out.status.success());
        assert_eq!(
            parse_remote_detect_agy_output(&out.stdout),
            Some(fake_agy.to_string_lossy().into_owned())
        );

        let _ = std::fs::remove_dir_all(&fake_home);
    }
}
