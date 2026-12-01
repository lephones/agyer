pub mod local;
pub(crate) mod pty;
pub mod ssh;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::mpsc;

use crate::agy_cli::ConversationSummary;
use crate::fs_guard::{DirListing, FileContent, FileMeta};

pub use local::LocalBackend;
pub use ssh::SshBackend;

/// Identifies the single target host bound to an `agyer` window (GEMINI.md §3.3 & §4.1).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default)]
pub enum HostId {
    #[default]
    Local,
    Ssh(String),
}

impl HostId {
    /// Canonical key used in `state.json` (`"local"` or `"ssh:<alias>"`).
    pub fn storage_key(&self) -> String {
        match self {
            Self::Local => "local".to_string(),
            Self::Ssh(alias) => format!("ssh:{alias}"),
        }
    }

    /// Parses a key stored in `state.json` back into a `HostId`.
    pub fn from_storage_key(key: &str) -> Self {
        if let Some(alias) = key.strip_prefix("ssh:") {
            if !alias.is_empty() {
                return Self::Ssh(alias.to_string());
            }
        }
        Self::Local
    }

    /// Human-readable label shown in the Host Switcher and window title bar.
    pub fn display_label(&self) -> String {
        match self {
            Self::Local => "Local".to_string(),
            Self::Ssh(alias) => format!("ssh:{alias}"),
        }
    }

    pub fn is_ssh(&self) -> bool {
        matches!(self, Self::Ssh(_))
    }

    pub fn ssh_alias(&self) -> Option<&str> {
        match self {
            Self::Local => None,
            Self::Ssh(alias) => Some(alias.as_str()),
        }
    }
}

impl fmt::Display for HostId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_label())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectionStatus {
    #[default]
    Connected,
    Connecting,
    Disconnected(Option<String>),
}

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("command `{command}` failed (exit {exit_code:?}): {stderr}")]
    CommandFailed {
        command: String,
        exit_code: Option<i32>,
        stderr: String,
    },
    #[error("`agy` CLI not found on {host}: {hint}")]
    AgyNotFound { host: String, hint: String },
    #[error("SSH connection disconnected: {0}")]
    SshDisconnected(String),
    #[error("path not found: {0}")]
    NotFound(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("PTY error: {0}")]
    PtyError(String),
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, BackendError>;

/// Filesystem change notification emitted by local FSEvents watchers (GEMINI.md §6.2 & §8.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsWatchEvent {
    Changed(String),
    Created(String),
    Removed(String),
    Rescan(String),
}

/// Thread-safe control channel for a live PTY session.
pub trait PtyControl: Send + Sync {
    /// Writes raw terminal input bytes to the PTY master.
    fn write(&self, data: &[u8]) -> Result<()>;
    /// Updates PTY dimensions (triggers SIGWINCH in the child process).
    fn resize(&self, cols: u16, rows: u16) -> Result<()>;
    /// Terminates the underlying PTY child process cleanly.
    fn kill(&self) -> Result<()>;
    /// Returns whether the PTY child process is still running.
    fn is_alive(&self) -> bool;
    /// Returns true if a foreground process (e.g., `agy`, `vim`) is running inside the shell PTY.
    fn has_foreground_process(&self) -> bool;
}

/// Live PTY handle returned by `HostBackend::spawn_shell_pty`.
pub struct PtyHandle {
    pub output_rx: mpsc::Receiver<Vec<u8>>,
    pub control: Arc<dyn PtyControl>,
}

/// Unified async backend interface abstracting Local macOS and OpenSSH ControlMaster hosts (GEMINI.md §4.1).
#[async_trait]
pub trait HostBackend: Send + Sync {
    fn host_id(&self) -> &HostId;
    async fn status(&self) -> ConnectionStatus;
    async fn home_dir(&self) -> Result<String>;
    async fn list_conversations(&self) -> Result<Vec<ConversationSummary>>;
    async fn compact_conversation(&self, id: &str) -> Result<()>;
    async fn clean_conversation(&self, id: &str) -> Result<()>;
    async fn list_dir(&self, path: &str, max_entries: usize) -> Result<DirListing>;
    async fn stat_file(&self, path: &str) -> Result<FileMeta>;
    async fn read_file_bytes(&self, path: &str, max_bytes: Option<u64>) -> Result<FileContent>;
    async fn write_file_bytes(&self, path: &str, bytes: &[u8]) -> Result<FileMeta>;
    async fn spawn_shell_pty(
        &self,
        initial_cwd: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<PtyHandle>;

    /// Lists conversations with a custom limit (e.g. `--limit 5` for Pending Session ID polling).
    async fn list_conversations_limited(&self, limit: usize) -> Result<Vec<ConversationSummary>> {
        let _ = limit;
        self.list_conversations().await
    }

    /// Probes connection liveness (`ssh -O check` for SSH; always `true` for Local).
    async fn check_connection(&self) -> Result<bool> {
        Ok(matches!(self.status().await, ConnectionStatus::Connected))
    }

    /// Spawns the initial interactive SSH handshake PTY (for fingerprint/password/2FA auth).
    async fn spawn_handshake_pty(&self, cols: u16, rows: u16) -> Result<PtyHandle> {
        self.spawn_shell_pty(None, cols, rows).await
    }

    /// Starts watching local paths via FSEvents (returns `Ok(None)` for SSH backends).
    fn watch_paths(&self, _paths: &[String]) -> Result<Option<mpsc::Receiver<FsWatchEvent>>> {
        Ok(None)
    }

    /// Reads conversation-to-workspace bindings from the host's unencrypted
    /// `~/.gemini/antigravity-cli/conversation_summaries.db` in strictly read-only mode.
    ///
    /// Best-effort: returns an empty map if the database is absent or unreadable.
    async fn read_conversation_projects(&self) -> BTreeMap<String, Vec<String>> {
        BTreeMap::new()
    }
}
