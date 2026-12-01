use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use notify::event::ModifyKind;
use notify::{Event, EventKind, RecursiveMode, Watcher};
use portable_pty::CommandBuilder;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::agy_cli::{
    build_clean_args, build_compact_args, build_list_args, parse_conversations_list,
    validate_clean_output, ConversationSummary,
};
use crate::backend::pty::spawn_pty_command;
use crate::backend::{
    BackendError, ConnectionStatus, FsWatchEvent, HostBackend, HostId, PtyHandle, Result,
};
use crate::config::AppConfig;
use crate::fs_guard::{
    inspect_sample, is_ignored_dir_name, is_protected_agy_internal_path, mime_hint_for_path,
    sort_dir_entries, truncate_dir_entries, DirEntry, DirListing, FileContent, FileKind, FileMeta,
    DEFAULT_MAX_DIR_ENTRIES, SAMPLE_BYTES_LEN,
};
use crate::session_db::read_local_conversation_projects;

const FSEVENTS_DEBOUNCE_MS: u64 = 200;
const WATCHER_IDLE_POLL_MS: u64 = 300;
const WATCHER_CHANNEL_CAPACITY: usize = 256;

/// Local macOS backend using native login shells, local FS, and FSEvents (GEMINI.md §4.2).
#[derive(Debug, Clone)]
pub struct LocalBackend {
    host_id: HostId,
    config: AppConfig,
    inherited_path: Option<String>,
}

impl LocalBackend {
    pub fn new(config: AppConfig, inherited_path: Option<String>) -> Self {
        Self {
            host_id: HostId::Local,
            config,
            inherited_path,
        }
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn inherited_path(&self) -> Option<&str> {
        self.inherited_path.as_deref()
    }

    /// Resolves the user's interactive login shell (`$SHELL`, defaulting to `/bin/zsh` on macOS).
    pub fn resolve_login_shell() -> String {
        if let Ok(shell) = std::env::var("SHELL") {
            let trimmed = shell.trim();
            if !trimmed.is_empty() && Path::new(trimmed).exists() {
                return trimmed.to_string();
            }
        }
        if Path::new("/bin/zsh").exists() {
            "/bin/zsh".to_string()
        } else {
            "/bin/sh".to_string()
        }
    }

    /// Queries the local login shell once to inherit user-configured `PATH` when launched from Finder/Dock.
    pub fn detect_login_shell_path() -> Option<String> {
        let shell = Self::resolve_login_shell();
        let output = std::process::Command::new(&shell)
            .args(["-l", "-c", "printf '%s' \"$PATH\""])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if path.is_empty() {
            None
        } else {
            Some(path)
        }
    }

    fn expand_local_path(&self, raw: &str) -> PathBuf {
        let trimmed = raw.trim();
        if trimmed == "~" {
            if let Some(home) = dirs::home_dir() {
                return home;
            }
        } else if let Some(rest) = trimmed.strip_prefix("~/") {
            if let Some(home) = dirs::home_dir() {
                return home.join(rest);
            }
        }
        PathBuf::from(trimmed)
    }

    async fn run_agy_command(&self, args: &[String]) -> Result<String> {
        let bin = self.config.agy_binary_for(&HostId::Local).to_string();
        let resolved_bin = resolve_executable_in_path(&bin, self.inherited_path.as_deref());
        let mut cmd = Command::new(&resolved_bin);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        if let Some(path) = self.inherited_path.as_deref().filter(|p| !p.is_empty()) {
            cmd.env("PATH", path);
        }

        let output = match cmd.output().await {
            Ok(out) => out,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(BackendError::AgyNotFound {
                    host: "Local".to_string(),
                    hint: format!(
                        "未在本机找到 `{bin}`。请确认已安装 agy CLI，或在 ~/.config/agyer/config.toml 的 [local] 下配置 agy_path。"
                    ),
                });
            }
            Err(err) => return Err(BackendError::Io(err)),
        };

        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }

        let exit_code = output.status.code();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if exit_code == Some(127) {
            return Err(BackendError::AgyNotFound {
                host: "Local".to_string(),
                hint: format!(
                    "未在本机找到 `{bin}`（exit 127）。请在 ~/.config/agyer/config.toml 的 [local] 下配置 agy_path。"
                ),
            });
        }

        Err(BackendError::CommandFailed {
            command: format!("{bin} {}", args.join(" ")),
            exit_code,
            stderr,
        })
    }
}

#[async_trait]
impl HostBackend for LocalBackend {
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    async fn status(&self) -> ConnectionStatus {
        ConnectionStatus::Connected
    }

    async fn home_dir(&self) -> Result<String> {
        dirs::home_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .ok_or_else(|| BackendError::Other("failed to determine local home directory".into()))
    }

    async fn list_conversations(&self) -> Result<Vec<ConversationSummary>> {
        let args = build_list_args(0);
        let stdout = self.run_agy_command(&args).await?;
        let mut items = parse_conversations_list(&stdout);
        // `agy conversations list --sort age` lists oldest-first; return newest-first by default.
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
        match dirs::home_dir() {
            Some(home) => read_local_conversation_projects(&home).await,
            None => BTreeMap::new(),
        }
    }

    async fn compact_conversation(&self, id: &str) -> Result<()> {
        let args = build_compact_args(id);
        let _ = self.run_agy_command(&args).await?;
        Ok(())
    }

    async fn clean_conversation(&self, id: &str) -> Result<()> {
        let args = build_clean_args(id);
        let stdout = self.run_agy_command(&args).await?;
        validate_clean_output(&stdout).map_err(BackendError::Other)?;
        Ok(())
    }

    async fn list_dir(&self, path: &str, max_entries: usize) -> Result<DirListing> {
        let resolved = self.expand_local_path(path);
        let cap = if max_entries == 0 {
            DEFAULT_MAX_DIR_ENTRIES
        } else {
            max_entries
        };
        let display_path = resolved.to_string_lossy().into_owned();

        tokio::task::spawn_blocking(move || read_local_dir_sync(&resolved, &display_path, cap))
            .await
            .map_err(|e| BackendError::Other(format!("list_dir task join error: {e}")))?
    }

    async fn stat_file(&self, path: &str) -> Result<FileMeta> {
        let resolved = self.expand_local_path(path);
        let display_path = resolved.to_string_lossy().into_owned();
        let meta = tokio::fs::metadata(&resolved)
            .await
            .map_err(|e| map_fs_error(e, &display_path))?;

        let modified_unix_secs = meta.modified().ok().and_then(system_time_to_unix_secs);
        if meta.is_dir() {
            return Ok(FileMeta {
                path: display_path,
                size_bytes: 0,
                modified_unix_secs,
                is_dir: true,
                kind: FileKind::Directory,
                mime_hint: Some("inode/directory".to_string()),
            });
        }

        let size_bytes = meta.len();
        let mut file = tokio::fs::File::open(&resolved)
            .await
            .map_err(|e| map_fs_error(e, &display_path))?;
        let sample_len = (size_bytes as usize).min(SAMPLE_BYTES_LEN);
        let mut sample = vec![0u8; sample_len];
        let mut filled = 0usize;
        while filled < sample_len {
            let n = file
                .read(&mut sample[filled..])
                .await
                .map_err(|e| map_fs_error(e, &display_path))?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        sample.truncate(filled);

        let kind = inspect_sample(&display_path, &sample);
        let mime_hint = mime_hint_for_path(&display_path, kind);
        Ok(FileMeta {
            path: display_path,
            size_bytes,
            modified_unix_secs,
            is_dir: false,
            kind,
            mime_hint,
        })
    }

    async fn read_file_bytes(&self, path: &str, max_bytes: Option<u64>) -> Result<FileContent> {
        let resolved = self.expand_local_path(path);
        let display_path = resolved.to_string_lossy().into_owned();
        let meta = tokio::fs::metadata(&resolved)
            .await
            .map_err(|e| map_fs_error(e, &display_path))?;

        if meta.is_dir() {
            return Err(BackendError::InvalidPath(format!(
                "cannot read directory as file: {display_path}"
            )));
        }

        let total_size_bytes = meta.len();
        let modified_unix_secs = meta.modified().ok().and_then(system_time_to_unix_secs);
        let mut file = tokio::fs::File::open(&resolved)
            .await
            .map_err(|e| map_fs_error(e, &display_path))?;

        let (bytes, truncated) = match max_bytes {
            Some(limit) if total_size_bytes > limit => {
                let cap = usize::try_from(limit).unwrap_or(usize::MAX);
                let mut buf = Vec::with_capacity(cap.min(1024 * 1024));
                let mut limited = file.take(limit);
                limited
                    .read_to_end(&mut buf)
                    .await
                    .map_err(|e| map_fs_error(e, &display_path))?;
                (buf, true)
            }
            _ => {
                let cap = usize::try_from(total_size_bytes).unwrap_or(0);
                let mut buf = Vec::with_capacity(cap.min(2 * 1024 * 1024));
                file.read_to_end(&mut buf)
                    .await
                    .map_err(|e| map_fs_error(e, &display_path))?;
                (buf, false)
            }
        };

        let sample_end = bytes.len().min(SAMPLE_BYTES_LEN);
        let kind = inspect_sample(&display_path, &bytes[..sample_end]);
        let mime_hint = mime_hint_for_path(&display_path, kind);

        let file_meta = FileMeta {
            path: display_path.clone(),
            size_bytes: total_size_bytes,
            modified_unix_secs,
            is_dir: false,
            kind,
            mime_hint,
        };

        Ok(FileContent {
            path: display_path,
            bytes,
            total_size_bytes,
            truncated,
            meta: file_meta,
        })
    }

    async fn write_file_bytes(&self, path: &str, bytes: &[u8]) -> Result<FileMeta> {
        let resolved = self.expand_local_path(path);
        let display_path = resolved.to_string_lossy().into_owned();
        let home_str = dirs::home_dir().map(|h| h.to_string_lossy().into_owned());

        if is_protected_agy_internal_path(&display_path, home_str.as_deref()) {
            return Err(BackendError::PermissionDenied(format!(
                "禁止直接写入 agy 内部目录文件（仅限只读浏览）: {display_path}"
            )));
        }
        // Also check canonicalized target/parent to prevent symlink escapes into agy internals.
        if let Ok(canon) = tokio::fs::canonicalize(&resolved).await {
            let canon_str = canon.to_string_lossy();
            if is_protected_agy_internal_path(&canon_str, home_str.as_deref()) {
                return Err(BackendError::PermissionDenied(format!(
                    "禁止直接写入 agy 内部目录文件（仅限只读浏览）: {display_path}"
                )));
            }
        }

        if let Ok(meta) = tokio::fs::metadata(&resolved).await {
            if meta.is_dir() {
                return Err(BackendError::InvalidPath(format!(
                    "cannot write to directory path: {display_path}"
                )));
            }
        }

        tokio::fs::write(&resolved, bytes)
            .await
            .map_err(|e| map_fs_error(e, &display_path))?;

        self.stat_file(&display_path).await
    }

    async fn spawn_shell_pty(
        &self,
        initial_cwd: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<PtyHandle> {
        let shell = Self::resolve_login_shell();
        let mut cmd = CommandBuilder::new(&shell);
        cmd.arg("-l");
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "agyer");
        if std::env::var_os("LANG").is_none() {
            cmd.env("LANG", "en_US.UTF-8");
        }

        if let Some(dir) = initial_cwd.map(str::trim).filter(|d| !d.is_empty()) {
            let resolved = self.expand_local_path(dir);
            if resolved.is_dir() {
                cmd.cwd(resolved);
            } else if let Some(home) = dirs::home_dir() {
                cmd.cwd(home);
            }
        } else if let Some(home) = dirs::home_dir() {
            cmd.cwd(home);
        }

        tokio::task::spawn_blocking(move || spawn_pty_command(cmd, cols, rows))
            .await
            .map_err(|e| BackendError::PtyError(format!("spawn_shell_pty join error: {e}")))?
    }

    fn watch_paths(&self, paths: &[String]) -> Result<Option<mpsc::Receiver<FsWatchEvent>>> {
        if paths.is_empty() {
            return Ok(None);
        }

        let mut watched_dirs: HashSet<PathBuf> = HashSet::new();
        let mut watched_files: HashSet<PathBuf> = HashSet::new();
        let mut raw_watch_targets: HashSet<PathBuf> = HashSet::new();

        for raw in paths {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let p = self.expand_local_path(trimmed);
            if p.is_dir() {
                let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                watched_dirs.insert(canon.clone());
                watched_dirs.insert(p.clone());
                raw_watch_targets.insert(canon);
            } else if p.is_file() {
                let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                watched_files.insert(canon.clone());
                watched_files.insert(p.clone());
                // Watch parent directory non-recursively so atomic temp+rename saves are captured.
                if let Some(parent) = canon.parent().or_else(|| p.parent()) {
                    if parent.is_dir() {
                        raw_watch_targets.insert(parent.to_path_buf());
                    }
                }
            } else if let Some(parent) = p.parent() {
                // Pending directory/file (e.g. brain/<id> not created yet): watch parent if present.
                if parent.is_dir() {
                    let canon_parent =
                        std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                    let expected = canon_parent.join(p.file_name().unwrap_or_default());
                    watched_files.insert(expected);
                    watched_files.insert(p.clone());
                    raw_watch_targets.insert(canon_parent);
                }
            }
        }

        if raw_watch_targets.is_empty() {
            return Ok(None);
        }

        let (raw_tx, raw_rx) = std_mpsc::channel::<notify::Result<Event>>();
        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = raw_tx.send(res);
        })
        .map_err(|e| BackendError::Other(format!("failed to create FSEvents watcher: {e}")))?;

        let mut registered = 0usize;
        for target in &raw_watch_targets {
            if let Err(err) = watcher.watch(target, RecursiveMode::NonRecursive) {
                tracing::warn!(path = %target.display(), %err, "failed to watch path");
            } else {
                registered += 1;
            }
        }
        if registered == 0 {
            return Ok(None);
        }

        let (out_tx, out_rx) = mpsc::channel(WATCHER_CHANNEL_CAPACITY);

        std::thread::Builder::new()
            .name("agyer-fsevents-debounce".to_string())
            .spawn(move || {
                // Keep `watcher` alive inside this thread until `out_tx` closes.
                let _watcher_guard = watcher;
                let debounce = Duration::from_millis(FSEVENTS_DEBOUNCE_MS);
                let idle_poll = Duration::from_millis(WATCHER_IDLE_POLL_MS);
                let mut pending: BTreeMap<String, FsWatchEvent> = BTreeMap::new();
                let mut flush_deadline: Option<Instant> = None;

                loop {
                    if out_tx.is_closed() {
                        break;
                    }

                    let timeout = match flush_deadline {
                        Some(dl) => dl.saturating_duration_since(Instant::now()),
                        None => idle_poll,
                    };

                    match raw_rx.recv_timeout(timeout) {
                        Ok(Ok(event)) => {
                            let converted =
                                convert_notify_event(&event, &watched_dirs, &watched_files);
                            if !converted.is_empty() {
                                for (key, fs_ev) in converted {
                                    pending.insert(key, fs_ev);
                                }
                                if flush_deadline.is_none() {
                                    flush_deadline = Some(Instant::now() + debounce);
                                }
                            }
                        }
                        Ok(Err(err)) => {
                            tracing::warn!(%err, "FSEvents watcher reported error");
                        }
                        Err(std_mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
                    }

                    if let Some(dl) = flush_deadline {
                        if Instant::now() >= dl {
                            for (_, ev) in std::mem::take(&mut pending) {
                                if out_tx.blocking_send(ev).is_err() {
                                    return;
                                }
                            }
                            flush_deadline = None;
                        }
                    }
                }
            })
            .map_err(|e| {
                BackendError::Other(format!("failed to spawn FSEvents debounce thread: {e}"))
            })?;

        Ok(Some(out_rx))
    }
}

fn read_local_dir_sync(dir: &Path, display_path: &str, max_entries: usize) -> Result<DirListing> {
    let dir_meta = std::fs::metadata(dir).map_err(|e| map_fs_error(e, display_path))?;
    if !dir_meta.is_dir() {
        return Err(BackendError::InvalidPath(format!(
            "path is not a directory: {display_path}"
        )));
    }

    let read_dir = std::fs::read_dir(dir).map_err(|e| map_fs_error(e, display_path))?;
    let mut entries = Vec::new();

    for item in read_dir {
        let Ok(entry) = item else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path();
        let sym_meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let is_symlink = sym_meta.file_type().is_symlink();
        let (is_dir, size_bytes, modified_unix_secs) = if is_symlink {
            match std::fs::metadata(&entry_path) {
                Ok(target_meta) => (
                    target_meta.is_dir(),
                    if target_meta.is_dir() {
                        0
                    } else {
                        target_meta.len()
                    },
                    target_meta.modified().ok().and_then(system_time_to_unix_secs),
                ),
                Err(_) => (false, 0, sym_meta.modified().ok().and_then(system_time_to_unix_secs)),
            }
        } else {
            (
                sym_meta.is_dir(),
                if sym_meta.is_dir() { 0 } else { sym_meta.len() },
                sym_meta.modified().ok().and_then(system_time_to_unix_secs),
            )
        };

        let is_hidden = name.starts_with('.');
        let is_ignored = is_dir && is_ignored_dir_name(&name);

        entries.push(DirEntry {
            name,
            path: entry_path.to_string_lossy().into_owned(),
            is_dir,
            is_symlink,
            is_hidden,
            is_ignored,
            size_bytes,
            modified_unix_secs,
        });
    }

    sort_dir_entries(&mut entries);
    let (kept, total_count, truncated) = truncate_dir_entries(entries, max_entries);

    Ok(DirListing {
        dir_path: display_path.to_string(),
        entries: kept,
        total_count,
        truncated,
    })
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|meta| meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_executable_in_path(bin: &str, inherited_path: Option<&str>) -> PathBuf {
    let bin_path = Path::new(bin);
    if bin.contains('/') || bin_path.is_absolute() {
        return bin_path.to_path_buf();
    }
    if let Some(path_str) = inherited_path.filter(|p| !p.is_empty()) {
        for dir in std::env::split_paths(path_str) {
            let candidate = dir.join(bin);
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    if let Some(env_path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&env_path) {
            let candidate = dir.join(bin);
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    if bin == "agy" {
        if let Some(home) = dirs::home_dir() {
            for rel in [".local/bin/agy", ".gemini/antigravity-cli/bin/agy"] {
                let candidate = home.join(rel);
                if is_executable_file(&candidate) {
                    return candidate;
                }
            }
        }
        for abs in ["/opt/homebrew/bin/agy", "/usr/local/bin/agy"] {
            let candidate = PathBuf::from(abs);
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    bin_path.to_path_buf()
}

fn convert_notify_event(
    event: &Event,
    watched_dirs: &HashSet<PathBuf>,
    watched_files: &HashSet<PathBuf>,
) -> Vec<(String, FsWatchEvent)> {
    let mut out = Vec::new();
    for raw_path in &event.paths {
        let matched = is_path_relevant(raw_path, watched_dirs, watched_files);
        if !matched {
            continue;
        }
        let p_str = raw_path.to_string_lossy().into_owned();
        let fs_ev = if event.need_rescan() {
            FsWatchEvent::Rescan(p_str.clone())
        } else {
            match &event.kind {
                EventKind::Create(_) => FsWatchEvent::Created(p_str.clone()),
                EventKind::Remove(_) => FsWatchEvent::Removed(p_str.clone()),
                EventKind::Modify(ModifyKind::Name(_)) => {
                    if raw_path.exists() {
                        FsWatchEvent::Changed(p_str.clone())
                    } else {
                        FsWatchEvent::Removed(p_str.clone())
                    }
                }
                EventKind::Modify(_) => FsWatchEvent::Changed(p_str.clone()),
                EventKind::Any | EventKind::Other => FsWatchEvent::Rescan(p_str.clone()),
                EventKind::Access(_) => continue,
            }
        };
        out.push((p_str, fs_ev));
    }
    out
}

fn is_path_relevant(
    candidate: &Path,
    watched_dirs: &HashSet<PathBuf>,
    watched_files: &HashSet<PathBuf>,
) -> bool {
    if watched_files.contains(candidate) || watched_dirs.contains(candidate) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(candidate) {
        if watched_files.contains(&canon) || watched_dirs.contains(&canon) {
            return true;
        }
        if let Some(parent) = canon.parent() {
            if watched_dirs.contains(parent) {
                return true;
            }
        }
    }
    if let Some(parent) = candidate.parent() {
        if watched_dirs.contains(parent) {
            return true;
        }
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            if watched_dirs.contains(&canon_parent) {
                return true;
            }
        }
    }
    false
}

fn map_fs_error(err: std::io::Error, path: &str) -> BackendError {
    match err.kind() {
        ErrorKind::NotFound => BackendError::NotFound(path.to_string()),
        ErrorKind::PermissionDenied => BackendError::PermissionDenied(path.to_string()),
        _ => BackendError::Io(err),
    }
}

fn system_time_to_unix_secs(t: SystemTime) -> Option<i64> {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).ok(),
        Err(err) => i64::try_from(err.duration().as_secs()).ok().map(|s| -s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agyer-local-test-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn local_fs_list_stat_and_read_with_truncation_and_binary_guard() {
        let dir = make_temp_dir("fs");
        std::fs::create_dir(dir.join("src")).unwrap();
        std::fs::create_dir(dir.join("target")).unwrap();
        std::fs::create_dir(dir.join(".hidden_dir")).unwrap();
        std::fs::write(dir.join("plan.md"), "# Plan\nHello 中文\n").unwrap();
        std::fs::write(dir.join("data.bin"), b"\x00\x01\x02\x03binary").unwrap();
        std::fs::write(dir.join("shot.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(dir.join("big.log"), "A".repeat(4096)).unwrap();

        let backend = LocalBackend::new(AppConfig::default(), None);

        // list_dir with truncation
        let listing = backend
            .list_dir(dir.to_str().unwrap(), 4)
            .await
            .expect("list_dir");
        assert_eq!(listing.total_count, 7);
        assert_eq!(listing.entries.len(), 4);
        assert!(listing.truncated);
        // Directories first, non-ignored before ignored
        assert!(listing.entries[0].is_dir);
        assert!(listing.entries.iter().any(|e| e.name == "target" && e.is_ignored));

        // stat_file classification
        let md_meta = backend
            .stat_file(dir.join("plan.md").to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(md_meta.kind, FileKind::Markdown);
        assert!(!md_meta.is_dir);

        let bin_meta = backend
            .stat_file(dir.join("data.bin").to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(bin_meta.kind, FileKind::Binary);

        let img_meta = backend
            .stat_file(dir.join("shot.png").to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(img_meta.kind, FileKind::Image);
        assert_eq!(img_meta.mime_hint.as_deref(), Some("image/png"));

        // read_file_bytes with head preview limit
        let head = backend
            .read_file_bytes(dir.join("big.log").to_str().unwrap(), Some(512))
            .await
            .unwrap();
        assert!(head.truncated);
        assert_eq!(head.total_size_bytes, 4096);
        assert_eq!(head.bytes.len(), 512);

        // read_file_bytes full
        let full = backend
            .read_file_bytes(dir.join("big.log").to_str().unwrap(), None)
            .await
            .unwrap();
        assert!(!full.truncated);
        assert_eq!(full.bytes.len(), 4096);

        // NotFound mapping
        let missing = backend
            .stat_file(dir.join("does-not-exist.rs").to_str().unwrap())
            .await
            .unwrap_err();
        assert!(matches!(missing, BackendError::NotFound(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_agy_not_found_returns_clear_error() {
        let mut cfg = AppConfig::default();
        cfg.local.agy_path = Some("/nonexistent/path/to/agy-missing-bin".into());
        let backend = LocalBackend::new(cfg, None);
        let err = backend.list_conversations().await.unwrap_err();
        assert!(matches!(err, BackendError::AgyNotFound { .. }));
    }

    #[tokio::test]
    async fn local_agy_cli_wrappers_work_via_inherited_path() {
        use std::os::unix::fs::PermissionsExt;

        let dir = make_temp_dir("mock-agy");
        let log_file = dir.join("invocations.log");
        let fake_agy = dir.join("agy");
        let script = format!(
            "#!/bin/sh\n\
             echo \"$*\" >> '{}'\n\
             if [ \"$1\" = \"conversations\" ] && [ \"$2\" = \"list\" ]; then\n\
               cat <<'EOF'\n\
Saved conversations: 3 (total 12.0 MB)\n\
\n\
ID                                    SIZE    MODIFIED          STATUS  TITLE\n\
11111111-1111-1111-1111-111111111111  1.0 MB  2026-09-01 10:00  idle    Oldest\n\
22222222-2222-2222-2222-222222222222  5.0 MB  2026-11-29 12:00  active  Newest\n\
33333333-3333-3333-3333-333333333333  6.0 MB  2026-10-15 08:30  idle    Middle\n\
EOF\n\
               exit 0\n\
             fi\n\
             exit 0\n",
            log_file.display()
        );
        std::fs::write(&fake_agy, script).unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let inherited = format!("{}:/usr/bin:/bin", dir.display());
        let backend = LocalBackend::new(AppConfig::default(), Some(inherited));

        let all = backend.list_conversations().await.expect("list all");
        assert_eq!(all.len(), 3);
        // Sorted newest-first
        assert_eq!(all[0].id, "22222222-2222-2222-2222-222222222222");
        assert_eq!(all[2].id, "11111111-1111-1111-1111-111111111111");

        let top2 = backend.list_conversations_limited(2).await.expect("list top 2");
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].id, "22222222-2222-2222-2222-222222222222");
        assert_eq!(top2[1].id, "33333333-3333-3333-3333-333333333333");

        backend
            .compact_conversation("22222222-2222-2222-2222-222222222222")
            .await
            .expect("compact");
        backend
            .clean_conversation("11111111-1111-1111-1111-111111111111")
            .await
            .expect("clean");

        let invocations = std::fs::read_to_string(&log_file).unwrap();
        assert!(invocations.contains("conversations list --limit 0 --sort age"));
        assert!(invocations.contains("conversations compact --yes 22222222-2222-2222-2222-222222222222"));
        assert!(invocations.contains("conversations clean --yes 11111111-1111-1111-1111-111111111111"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_pty_lifecycle_io_resize_foreground_detection_and_clean_kill() {
        let dir = make_temp_dir("pty");
        let backend = LocalBackend::new(AppConfig::default(), None);

        let mut pty = backend
            .spawn_shell_pty(Some(dir.to_str().unwrap()), 80, 24)
            .await
            .expect("spawn local login shell PTY");

        assert!(pty.control.is_alive());
        pty.control.resize(120, 40).expect("resize PTY");

        // Send echo marker and wait for output
        pty.control
            .write(b"echo AGYER_PTY_OK\n")
            .expect("write to PTY");

        let mut collected = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), pty.output_rx.recv()).await {
                Ok(Some(chunk)) => {
                    collected.push_str(&String::from_utf8_lossy(&chunk));
                    if collected.contains("AGYER_PTY_OK") {
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
        assert!(
            collected.contains("AGYER_PTY_OK"),
            "expected PTY output marker, got: {collected:?}"
        );

        // Wait briefly for shell to settle at prompt, then check idle vs foreground process
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !pty.control.has_foreground_process(),
            "idle shell prompt should not report a foreground process"
        );

        // Launch a foreground child command inside the shell
        pty.control.write(b"sleep 5\n").expect("launch sleep");
        let mut saw_fg = false;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if pty.control.has_foreground_process() {
                saw_fg = true;
                break;
            }
        }
        assert!(saw_fg, "running `sleep 5` should be detected as foreground process");

        // Clean kill should terminate without leaving alive=true
        pty.control.kill().expect("kill PTY");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!pty.control.is_alive());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_fsevents_watcher_debounces_and_emits_changes() {
        let dir = make_temp_dir("watch");
        let file = dir.join("watched.txt");
        std::fs::write(&file, "v1").unwrap();

        let backend = LocalBackend::new(AppConfig::default(), None);
        let mut rx = backend
            .watch_paths(&[dir.to_string_lossy().into_owned()])
            .expect("start watcher")
            .expect("watcher receiver");

        // Give macOS FSEvents stream a moment to attach
        tokio::time::sleep(Duration::from_millis(200)).await;

        std::fs::write(&file, "v2").unwrap();
        std::fs::write(dir.join("created.md"), "# New").unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("should receive debounced FSEvents notification within 3s")
            .expect("channel still open");

        match ev {
            FsWatchEvent::Changed(p)
            | FsWatchEvent::Created(p)
            | FsWatchEvent::Rescan(p)
            | FsWatchEvent::Removed(p) => {
                assert!(
                    p.contains("watched.txt") || p.contains("created.md") || p.contains("agyer-local-test-watch"),
                    "unexpected watched path: {p}"
                );
            }
        }

        // Dropping rx should cleanly tear down background thread & watcher
        drop(rx);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
