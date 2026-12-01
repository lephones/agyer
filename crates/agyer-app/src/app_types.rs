use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use agyer_core::agy_cli::{AgyLaunchOptions, ConversationStatus};
use agyer_core::backend::HostId;
use agyer_core::config::AppConfig;
use agyer_core::fs_guard::FileKind;
use agyer_core::state::AppState;
use gpui::{actions, App, Global, Window};
use tokio::runtime::Handle as TokioHandle;

// Global keyboard actions matching GEMINI.md §9.3.
actions!(
    agyer,
    [
        ToggleSessionsSidebar,
        ToggleFilesSidebar,
        FocusTab1,
        FocusTab2,
        FocusTab3,
        FocusTab4,
        FocusTab5,
        FocusTab6,
        FocusTab7,
        FocusTab8,
        FocusTab9,
        NewManualTerminal,
        CloseActiveTab,
        NewWindow,
        FocusSessionSearch,
        FindInActiveView,
        SaveActiveFile,
        ClearTerminal,
        TerminalTab,
        TerminalTabPrev,
        OpenPreferences,
        QuitApp,
        ClipboardSingleLineJoin,
        ClipboardSingleLineSpace,
        OpenScriptsDir,
    ]
);

static NEXT_TAB_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_TERMINAL_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TabId(pub u64);

impl TabId {
    pub fn next() -> Self {
        Self(NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalId(pub u64);

impl TerminalId {
    pub fn next() -> Self {
        Self(NEXT_TERMINAL_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// Two-state display mode for Markdown / HTML viewer tabs:
/// - `Preview`: side-by-side split (source on the left, rendered preview on the right)
/// - `Source`: source-only view
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MarkdownViewMode {
    #[default]
    Preview,
    Source,
}

/// Request to open (or focus an existing) read-only file tab in Column 3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFileRequest {
    pub path: String,
    pub line_start: Option<usize>,
    pub line_end: Option<usize>,
    pub col: Option<usize>,
}

impl OpenFileRequest {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            line_start: None,
            line_end: None,
            col: None,
        }
    }

    pub fn with_lines(
        path: impl Into<String>,
        line_start: Option<usize>,
        line_end: Option<usize>,
        col: Option<usize>,
    ) -> Self {
        Self {
            path: path.into(),
            line_start,
            line_end,
            col,
        }
    }
}

/// Metadata tracked for each read-only file/Markdown/image tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTabState {
    pub path: String,
    pub display_name: String,
    pub kind: FileKind,
    pub target_line_start: Option<usize>,
    pub target_line_end: Option<usize>,
    pub target_col: Option<usize>,
    pub markdown_mode: MarkdownViewMode,
    pub last_modified_unix_secs: Option<i64>,
    pub truncated_preview: bool,
    pub total_size_bytes: u64,
}

impl FileTabState {
    pub fn from_request(req: &OpenFileRequest, kind: FileKind) -> Self {
        let display_name = std::path::Path::new(&req.path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&req.path)
            .to_string();
        Self {
            path: req.path.clone(),
            display_name,
            kind,
            target_line_start: req.line_start,
            target_line_end: req.line_end,
            target_col: req.col,
            markdown_mode: MarkdownViewMode::Preview,
            last_modified_unix_secs: None,
            truncated_preview: false,
            total_size_bytes: 0,
        }
    }
}

/// Three tab categories in Column 3 (GEMINI.md §7.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabKind {
    /// Permanently pinned at index 0; never closable.
    PrimaryAgyTerminal,
    /// User-created standalone terminal; independent from Column 1 session clicks.
    ManualTerminal(TerminalId),
    /// Closable read-only code/Markdown/image tab.
    FileViewer(FileTabState),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabDescriptor {
    pub id: TabId,
    pub title: String,
    pub kind: TabKind,
}

impl TabDescriptor {
    pub fn is_closable(&self) -> bool {
        !matches!(self.kind, TabKind::PrimaryAgyTerminal)
    }

    pub fn is_file_viewer(&self) -> bool {
        matches!(self.kind, TabKind::FileViewer(_))
    }

    pub fn file_path(&self) -> Option<&str> {
        match &self.kind {
            TabKind::FileViewer(f) => Some(f.path.as_str()),
            _ => None,
        }
    }
}

/// Merged session row displayed in Column 1 (GEMINI.md §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionViewItem {
    pub id: String,
    pub title: String,
    pub size_display: String,
    pub modified_display: String,
    pub status: ConversationStatus,
    pub project_dir: Option<String>,
    pub extra_dirs: Vec<String>,
    pub pinned: bool,
    pub is_attached: bool,
    pub is_browsing: bool,
    pub is_pending: bool,
}

/// High-level UI events emitted by subviews up to `WorkspaceView`.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum WorkspaceEvent {
    SwitchHost(HostId),
    OpenHostInNewWindow(HostId),
    SelectBrowsingSession(String),
    AttachSessionToPrimaryTerminal(String),
    OpenSessionInNewWindow(String),
    StartNewSession(AgyLaunchOptions),
    BindSessionProjectDir {
        conversation_id: String,
        project_dir: String,
        extra_dirs: Vec<String>,
    },
    TogglePinSession(String),
    CompactSession(String),
    CleanSession(String),
    RefreshSessions,
    RefreshFiles,
    AttachCurrentBrowsingSession,
    OpenFile(OpenFileRequest),
    OpenExternalUrl(String),
    ActivateTab(TabId),
    CloseTab(TabId),
    CloseOtherFileTabs(TabId),
    CloseAllFileTabs,
    NewManualTerminal,
    ReconnectSsh,
}

pub type OpenFileCallback = Arc<dyn Fn(OpenFileRequest, &mut Window, &mut App) + Send + Sync>;
pub type OpenUrlCallback = Arc<dyn Fn(String, &mut Window, &mut App) + Send + Sync>;
pub type WorkspaceEventCallback = Arc<dyn Fn(WorkspaceEvent, &mut Window, &mut App) + Send + Sync>;

/// Global GPUI handle to the shared Tokio runtime (zero blocking I/O on UI thread).
#[derive(Clone)]
pub struct TokioRuntimeGlobal {
    pub handle: TokioHandle,
}

impl Global for TokioRuntimeGlobal {}

/// Global shared read-only snapshot of `AppConfig` plus inherited login-shell `PATH`.
#[derive(Clone)]
pub struct AppGlobals {
    pub config: AppConfig,
    pub state: AppState,
    pub inherited_path: Option<String>,
}

impl Global for AppGlobals {}

/// Formats the window title according to GEMINI.md §3.1:
/// `agyer — [Local] · <session or Terminal>` or `agyer — [ssh:<alias>] · <session or Terminal>`.
pub fn format_window_title(host: &HostId, active_session_title: Option<&str>) -> String {
    let suffix = active_session_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Terminal");
    format!("agyer — [{}] · {}", host.display_label(), suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_title_matches_spec() {
        assert_eq!(
            format_window_title(&HostId::Local, None),
            "agyer — [Local] · Terminal"
        );
        assert_eq!(
            format_window_title(&HostId::Local, Some("重构鉴权模块")),
            "agyer — [Local] · 重构鉴权模块"
        );
        assert_eq!(
            format_window_title(&HostId::Ssh("prod-gpu".into()), Some("训练任务")),
            "agyer — [ssh:prod-gpu] · 训练任务"
        );
    }
}
