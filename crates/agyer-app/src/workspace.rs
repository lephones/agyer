use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use agyer_core::agy_cli::{
    brain_dir_for, build_new_session_command, build_resume_command, sort_conversations,
    AgyLaunchOptions, ConversationStatus, ConversationSummary, PendingSessionTracker,
};
use agyer_core::backend::{
    BackendError, ConnectionStatus, FsWatchEvent, HostBackend, HostId, LocalBackend, SshBackend,
};
use agyer_core::config::{AppConfig, ThemeMode};
use agyer_core::fs_guard::{should_preview_head_only, FileContentCache, FileKind};
use agyer_core::hyperlink::resolve_file_path;
use agyer_core::scripts::{
    clipboard_to_single_line_join, clipboard_to_single_line_space, discover_scripts,
    ensure_scripts_dir, run_script, ScriptInput, ScriptOutput, UserScript, DEFAULT_SCRIPT_TIMEOUT,
};
use agyer_core::ssh_config::load_ssh_hosts;
use agyer_core::state::AppState;
use gpui::{
    div, px, AnyView, AnyWindowHandle, App, AppContext, ClipboardItem, Context, CursorStyle,
    Entity, FocusHandle, Focusable, FontWeight, Global, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement,
    PathPromptOptions, Pixels, Point, Render, SharedString, Styled, Subscription, Task, Window,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::Sizable as _;
use tokio::runtime::Handle as TokioHandle;
use tracing::{debug, info, warn};

use crate::app_types::{
    format_window_title, AppGlobals, ClearTerminal, ClipboardSingleLineJoin,
    ClipboardSingleLineSpace, CloseActiveTab, FileTabState, FindInActiveView, FocusSessionSearch,
    FocusTab1, FocusTab2, FocusTab3, FocusTab4, FocusTab5, FocusTab6, FocusTab7, FocusTab8,
    FocusTab9, NewManualTerminal, OpenFileCallback, OpenFileRequest, OpenPreferences,
    OpenScriptsDir, OpenUrlCallback, SaveActiveFile, SessionViewItem, TabDescriptor, TabId,
    TabKind, TerminalId,
    ToggleFilesSidebar, ToggleSessionsSidebar, TokioRuntimeGlobal, WorkspaceEvent,
    WorkspaceEventCallback,
};
use crate::code_viewer::{CodeViewerView, ViewerActionCallback, ViewerSaveCallback};
use crate::image_viewer::ImageViewerView;
use crate::markdown_viewer::MarkdownViewerView;
use crate::sidebar_files::FilesSidebarView;
use crate::sidebar_sessions::{
    shorten_home_path, HostSwitcherPopoverView, NewSessionDialogView, SessionsSidebarView,
    SessionsUiRequest,
};
use crate::tab_container::TabContainerView;
use crate::terminal_view::{BrainIdDetectedCallback, PtyExitedCallback, TerminalView};
use crate::theme::{sync_gpui_component_theme, AlertTone, ThemePalette};

pub const COL1_DEFAULT_WIDTH: f32 = 220.0;
pub const COL1_MIN_WIDTH: f32 = 160.0;
pub const COL1_MAX_WIDTH: f32 = 360.0;

pub const COL2_DEFAULT_WIDTH: f32 = 260.0;
pub const COL2_MIN_WIDTH: f32 = 180.0;
pub const COL2_MAX_WIDTH: f32 = 480.0;

const PENDING_SESSION_UI_ID: &str = "__agyer_pending_session__";
const DEFAULT_PTY_COLS: u16 = 120;
const DEFAULT_PTY_ROWS: u16 = 36;
const FILE_CACHE_MAX_ENTRIES: usize = 128;
const FILE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

pub type WindowLaunchFn = Arc<dyn Fn(HostId, Option<String>, &mut App) + Send + Sync>;

/// Global callback registered by `main.rs` so any `WorkspaceView` can spawn a new window
/// for a target `HostId` and optional initial session ID to attach immediately.
#[derive(Clone)]
pub struct WindowLauncherGlobal {
    pub open_window: WindowLaunchFn,
}

impl Global for WindowLauncherGlobal {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResizeDragTarget {
    Col1,
    Col2,
}

#[derive(Debug, Clone, Copy)]
struct ActiveResizeDrag {
    target: ResizeDragTarget,
    start_x: f32,
    start_width: f32,
}

#[derive(Clone)]
enum FileViewerEntity {
    Code(Entity<CodeViewerView>),
    Markdown(Entity<MarkdownViewerView>),
    Image(Entity<ImageViewerView>),
}

impl FileViewerEntity {
    fn set_palette(&self, palette: ThemePalette, cx: &mut App) {
        match self {
            Self::Code(v) => v.update(cx, |view, cx| view.set_palette(palette, cx)),
            Self::Markdown(v) => v.update(cx, |view, cx| view.set_palette(palette, cx)),
            Self::Image(v) => v.update(cx, |view, cx| view.set_palette(palette, cx)),
        }
    }
}

#[derive(Clone)]
struct OpenFileEntry {
    path: String,
    kind: FileKind,
    viewer: FileViewerEntity,
    last_modified_unix_secs: Option<i64>,
    last_size_bytes: u64,
    loaded_full: bool,
}

#[derive(Clone)]
struct SessionContextMenuState {
    session: SessionViewItem,
    position: Point<Pixels>,
}

struct BindProjectModalData {
    session_id: String,
    session_title: String,
    attach_after: bool,
    interrupt_before_attach: bool,
    input: Entity<InputState>,
    recent_dirs: Vec<String>,
    _sub: Subscription,
}

enum WorkspaceModal {
    NewSession(Entity<NewSessionDialogView>),
    Preferences,
    HostSwitchGuard { target: HostId },
    AttachSessionGuard { session_id: String, session_title: String },
    StartNewSessionGuard { options: AgyLaunchOptions },
    BindProjectDir(BindProjectModalData),
    ConfirmCleanSession { session_id: String, session_title: String },
}

/// Root single-window, single-host three-column workspace orchestrator (GEMINI.md §3–§9).
pub struct WorkspaceView {
    host_id: HostId,
    host_generation: u64,
    connection_status: ConnectionStatus,
    backend: Arc<dyn HostBackend>,
    config: AppConfig,
    state: AppState,
    inherited_path: Option<String>,
    palette: ThemePalette,
    home_dir: Option<String>,
    active_session_title: Option<String>,
    raw_conversations: Vec<ConversationSummary>,
    browsing_session_id: Option<String>,
    attached_session_id: Option<String>,
    pending_session: Option<PendingSessionTracker>,
    initial_attach_session_id: Option<String>,
    primary_pty_attached: bool,
    handshake_pty_attached: bool,
    reconnect_resume_session_id: Option<String>,
    col1_width: f32,
    col2_width: f32,
    col1_collapsed: bool,
    col2_collapsed: bool,
    window_is_active: bool,
    active_drag: Option<ActiveResizeDrag>,
    sessions_sidebar: Entity<SessionsSidebarView>,
    files_sidebar: Entity<FilesSidebarView>,
    tab_container: Entity<TabContainerView>,
    manual_terminals: HashMap<TabId, Entity<TerminalView>>,
    open_files: HashMap<TabId, OpenFileEntry>,
    file_cache: FileContentCache,
    _window_handle: AnyWindowHandle,
    host_switcher_popover: Option<Entity<HostSwitcherPopoverView>>,
    app_menu_open: bool,
    user_scripts: Vec<UserScript>,
    session_context_menu: Option<SessionContextMenuState>,
    modal: Option<WorkspaceModal>,
    ssh_disconnected_banner: Option<String>,
    ssh_reconnected_resume_hint: Option<String>,
    toast_banner: Option<(String, bool)>,
    focus_handle: FocusHandle,
    _ssh_handshake_task: Option<Task<()>>,
    _ssh_brain_poll_task: Option<Task<()>>,
    _pending_discovery_task: Option<Task<()>>,
    _fs_watch_task: Option<Task<()>>,
    _save_state_task: Option<Task<()>>,
    _toast_clear_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl WorkspaceView {
    #[allow(dead_code)]
    pub fn new(
        host_id: HostId,
        config: AppConfig,
        state: AppState,
        inherited_path: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_initial_session(host_id, None, config, state, inherited_path, window, cx)
    }

    pub fn new_with_initial_session(
        host_id: HostId,
        initial_attach_session_id: Option<String>,
        config: AppConfig,
        state: AppState,
        inherited_path: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let appearance = window.appearance();
        sync_gpui_component_theme(config.ui.theme, config.ui.font_size, appearance, Some(window), cx);
        let palette = ThemePalette::resolve(config.ui.theme, appearance);

        let backend = build_backend(&host_id, &config, inherited_path.clone());

        let col1_width = clamp_col1_width(if state.window.col1_width > 0.0 {
            state.window.col1_width
        } else {
            config.ui.sidebar_sessions_width
        });
        let col2_width = clamp_col2_width(if state.window.col2_width > 0.0 {
            state.window.col2_width
        } else {
            config.ui.sidebar_files_width
        });
        let col1_collapsed = state.window.col1_collapsed;
        let col2_collapsed = state.window.col2_collapsed;

        let ssh_hosts = load_ssh_hosts();
        let initial_status = if host_id.is_ssh() {
            ConnectionStatus::Connecting
        } else {
            ConnectionStatus::Connected
        };

        let weak_self = cx.entity().downgrade();

        let event_cb: WorkspaceEventCallback = {
            let weak = weak_self.clone();
            Arc::new(move |event, window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.handle_workspace_event(event, window, cx);
                });
            })
        };

        let sessions_ui_cb = {
            let weak = weak_self.clone();
            Arc::new(move |req: SessionsUiRequest, window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    this.handle_sessions_ui_request(req, window, cx);
                });
            })
        };

        let load_dir_cb = {
            let weak = weak_self.clone();
            Arc::new(move |dir_path: String, window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    this.load_directory(dir_path, window, cx);
                    this.rebuild_local_fs_watcher(window, cx);
                });
            })
        };

        let bind_dir_cb = {
            let weak = weak_self.clone();
            Arc::new(move |dropped_dir: Option<String>, window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    this.handle_files_bind_dir_request(dropped_dir, window, cx);
                });
            })
        };

        let toggle_hidden_cb = {
            let weak = weak_self.clone();
            Arc::new(move |show: bool, _window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, _cx| {
                    this.config.viewer.show_hidden_files = show;
                });
            })
        };

        let sessions_sidebar = cx.new(|cx| {
            let mut view = SessionsSidebarView::new(host_id.clone(), palette, cx);
            view.set_host_status(host_id.clone(), initial_status.clone(), cx);
            view.set_ssh_hosts(ssh_hosts, cx);
            view.set_on_event(event_cb.clone());
            view.set_on_ui_request(sessions_ui_cb);
            view
        });

        let files_sidebar = cx.new(|cx| {
            let mut view = FilesSidebarView::new(config.viewer.show_hidden_files, palette, cx);
            view.set_host_context(host_id.clone(), None, false, cx);
            view.set_on_event(event_cb.clone());
            view.set_on_request_load_dir(load_dir_cb);
            view.set_on_request_bind_dir(bind_dir_cb);
            view.set_on_toggle_hidden(toggle_hidden_cb);
            view
        });

        let window_handle = window.window_handle();
        let tab_container = Self::create_tab_container(
            &weak_self,
            window_handle,
            host_id.clone(),
            config.terminal.clone(),
            palette,
            event_cb,
            cx,
        );

        let title = format_window_title(&host_id, None);
        window.set_window_title(&title);

        let appearance_sub = {
            let weak = weak_self.clone();
            window.observe_window_appearance(move |window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.refresh_theme(window, cx);
                });
            })
        };

        let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
            let b = window.bounds();
            let w: f32 = b.size.width.into();
            let h: f32 = b.size.height.into();
            if w >= 600.0 && h >= 400.0 {
                this.state.window.width = w;
                this.state.window.height = h;
                this.schedule_state_save(window, cx);
            }
        });

        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            this.window_is_active = window.is_window_active();
            if this.window_is_active && this.host_id.is_ssh() {
                this.poll_ssh_brain_once(window, cx);
            }
        });

        let quit_sub = cx.on_app_quit(|this, cx| {
            this.kill_all_ptys(cx);
            this.persist_state_now(cx);
            async {}
        });

        {
            let weak = weak_self.clone();
            window.on_window_should_close(cx, move |_window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.kill_all_ptys(cx);
                    this.persist_state_now(cx);
                });
                true
            });
        }

        let mut workspace = Self {
            host_id,
            host_generation: 1,
            connection_status: initial_status,
            backend,
            config,
            state,
            inherited_path,
            palette,
            home_dir: None,
            active_session_title: None,
            raw_conversations: Vec::new(),
            browsing_session_id: None,
            attached_session_id: None,
            pending_session: None,
            initial_attach_session_id,
            primary_pty_attached: false,
            handshake_pty_attached: false,
            reconnect_resume_session_id: None,
            col1_width,
            col2_width,
            col1_collapsed,
            col2_collapsed,
            window_is_active: window.is_window_active(),
            active_drag: None,
            sessions_sidebar,
            files_sidebar,
            tab_container,
            manual_terminals: HashMap::new(),
            open_files: HashMap::new(),
            file_cache: FileContentCache::new(FILE_CACHE_MAX_ENTRIES, FILE_CACHE_MAX_BYTES),
            _window_handle: window_handle,
            host_switcher_popover: None,
            app_menu_open: false,
            user_scripts: Vec::new(),
            session_context_menu: None,
            modal: None,
            ssh_disconnected_banner: None,
            ssh_reconnected_resume_hint: None,
            toast_banner: None,
            focus_handle: cx.focus_handle(),
            _ssh_handshake_task: None,
            _ssh_brain_poll_task: None,
            _pending_discovery_task: None,
            _fs_watch_task: None,
            _save_state_task: None,
            _toast_clear_task: None,
            _subscriptions: vec![appearance_sub, bounds_sub, activation_sub, quit_sub],
        };

        workspace.bootstrap_current_host(window, cx);
        workspace
    }

    fn create_tab_container(
        weak_self: &gpui::WeakEntity<Self>,
        window_handle: AnyWindowHandle,
        host_id: HostId,
        terminal_config: agyer_core::config::TerminalConfig,
        palette: ThemePalette,
        event_cb: WorkspaceEventCallback,
        cx: &mut Context<Self>,
    ) -> Entity<TabContainerView> {
        let open_file_cb = Self::make_open_file_cb(weak_self);
        let open_url_cb = Self::make_open_url_cb(weak_self);
        let brain_id_cb = Self::make_brain_id_detected_cb(weak_self, window_handle);
        let pty_exited_cb = Self::make_primary_pty_exited_cb(weak_self, window_handle);
        cx.new(|cx| {
            let mut tc = TabContainerView::new(host_id, terminal_config, palette, cx);
            tc.set_on_event(event_cb);
            tc.primary_terminal().update(cx, |term, _cx| {
                term.set_on_open_file(open_file_cb);
                term.set_on_open_url(open_url_cb);
                term.set_on_brain_id_detected(brain_id_cb);
                term.set_on_pty_exited(pty_exited_cb);
            });
            tc
        })
    }

    fn make_primary_pty_exited_cb(
        weak_self: &gpui::WeakEntity<Self>,
        window_handle: AnyWindowHandle,
    ) -> PtyExitedCallback {
        let weak = weak_self.clone();
        Arc::new(move |cx| {
            let weak_inner = weak.clone();
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = weak_inner.update(cx, |this, cx| {
                    this.handle_primary_pty_exited(window, cx);
                });
            });
        })
    }

    fn handle_primary_pty_exited(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.host_id.is_ssh() {
            return;
        }
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);
        cx.spawn_in(window, async move |this, cx| {
            let alive = tokio
                .spawn(async move { backend.check_connection().await })
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
            if !alive {
                let _ = this.update(cx, |view, cx| {
                    if view.host_generation == generation && view.host_id.is_ssh() {
                        view.mark_ssh_disconnected("远端 SSH 会话已断开".to_string(), cx);
                    }
                });
            }
        })
        .detach();
    }

    fn make_brain_id_detected_cb(
        weak_self: &gpui::WeakEntity<Self>,
        window_handle: AnyWindowHandle,
    ) -> BrainIdDetectedCallback {
        let weak = weak_self.clone();
        Arc::new(move |detected_id, cx| {
            let weak_inner = weak.clone();
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = weak_inner.update(cx, |this, cx| {
                    this.handle_terminal_brain_id_detected(detected_id, window, cx);
                });
            });
        })
    }

    fn handle_terminal_brain_id_detected(
        &mut self,
        detected_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_promote = self
            .pending_session
            .as_ref()
            .is_some_and(|tracker| !tracker.baseline_ids.contains(&detected_id));
        if should_promote {
            self.promote_pending_session(detected_id, window, cx);
        }
    }

    fn make_open_file_cb(weak_self: &gpui::WeakEntity<Self>) -> OpenFileCallback {
        let weak = weak_self.clone();
        Arc::new(move |req, window, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.open_file(req, window, cx);
            });
        })
    }

    fn make_open_url_cb(weak_self: &gpui::WeakEntity<Self>) -> OpenUrlCallback {
        let weak = weak_self.clone();
        Arc::new(move |url, window, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.open_external_url(&url, window, cx);
            });
        })
    }

    fn tokio_handle(&self, cx: &App) -> TokioHandle {
        cx.global::<TokioRuntimeGlobal>().handle.clone()
    }

    #[allow(dead_code)]
    pub fn host_id(&self) -> &HostId {
        &self.host_id
    }

    #[allow(dead_code)]
    pub fn backend(&self) -> &Arc<dyn HostBackend> {
        &self.backend
    }

    #[allow(dead_code)]
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    #[allow(dead_code)]
    pub fn state(&self) -> &AppState {
        &self.state
    }

    #[allow(dead_code)]
    pub fn sessions_sidebar(&self) -> &Entity<SessionsSidebarView> {
        &self.sessions_sidebar
    }

    #[allow(dead_code)]
    pub fn files_sidebar(&self) -> &Entity<FilesSidebarView> {
        &self.files_sidebar
    }

    #[allow(dead_code)]
    pub fn tab_container(&self) -> &Entity<TabContainerView> {
        &self.tab_container
    }

    pub fn update_window_title(
        &mut self,
        session_title: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_session_title = session_title;
        let title = format_window_title(&self.host_id, self.active_session_title.as_deref());
        window.set_window_title(&title);
        cx.notify();
    }

    pub fn toggle_col1(&mut self, cx: &mut Context<Self>) {
        self.col1_collapsed = !self.col1_collapsed;
        self.state.window.col1_collapsed = self.col1_collapsed;
        cx.notify();
    }

    pub fn toggle_col2(&mut self, cx: &mut Context<Self>) {
        self.col2_collapsed = !self.col2_collapsed;
        self.state.window.col2_collapsed = self.col2_collapsed;
        cx.notify();
    }

    fn refresh_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let appearance = window.appearance();
        sync_gpui_component_theme(
            self.config.ui.theme,
            self.config.ui.font_size,
            appearance,
            Some(window),
            cx,
        );
        let palette = ThemePalette::resolve(self.config.ui.theme, appearance);
        self.palette = palette;
        self.sessions_sidebar
            .update(cx, |v, cx| v.set_palette(palette, cx));
        self.files_sidebar
            .update(cx, |v, cx| v.set_palette(palette, cx));
        self.tab_container
            .update(cx, |v, cx| v.set_palette(palette, cx));
        for term in self.manual_terminals.values() {
            term.update(cx, |t, cx| t.set_palette(palette, cx));
        }
        for file in self.open_files.values() {
            file.viewer.set_palette(palette, cx);
        }
        if let Some(pop) = &self.host_switcher_popover {
            pop.update(cx, |p, cx| p.set_palette(palette, cx));
        }
        if let Some(WorkspaceModal::NewSession(dlg)) = &self.modal {
            dlg.update(cx, |d, cx| d.set_palette(palette, cx));
        }
        cx.notify();
    }

    fn show_toast(&mut self, message: impl Into<String>, is_error: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.toast_banner = Some((message.into(), is_error));
        cx.notify();
        self._toast_clear_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(3500))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.toast_banner = None;
                cx.notify();
            });
        }));
    }

    fn sync_state_to_globals(&self, cx: &mut App) {
        if cx.has_global::<AppGlobals>() {
            cx.global_mut::<AppGlobals>().state = self.state.clone();
        }
    }

    fn persist_state_now(&self, cx: &mut App) {
        self.sync_state_to_globals(cx);
        if let Err(err) = self.state.save() {
            warn!("failed to persist state.json: {err}");
        }
    }

    fn schedule_state_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_state_to_globals(cx);
        let snapshot = self.state.clone();
        let tokio = self.tokio_handle(cx);
        self._save_state_task = Some(cx.spawn_in(window, async move |_this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let _ = tokio
                .spawn_blocking(move || {
                    if let Err(err) = snapshot.save() {
                        warn!("failed to save state.json: {err}");
                    }
                })
                .await;
        }));
    }

    fn kill_all_ptys(&mut self, cx: &mut Context<Self>) {
        self.primary_pty_attached = false;
        self.handshake_pty_attached = false;
        self.tab_container
            .update(cx, |tc, cx| tc.kill_all_terminals(cx));
        for (_, term) in self.manual_terminals.drain() {
            term.update(cx, |t, _| t.kill_pty());
        }
    }

    fn is_primary_terminal_busy(&self, cx: &App) -> bool {
        let primary = self.tab_container.read(cx).primary_terminal();
        primary.read(cx).has_foreground_process() || self.pending_session.is_some()
    }

    fn has_active_terminals_for_host_switch(&self, cx: &App) -> bool {
        self.tab_container
            .read(cx)
            .has_any_active_terminal_work(cx)
            || self.pending_session.is_some()
            || !self.manual_terminals.is_empty()
    }

    fn primary_terminal_dimensions(&self, cx: &App) -> (u16, u16) {
        let (cols, rows) = self
            .tab_container
            .read(cx)
            .primary_terminal()
            .read(cx)
            .current_dimensions();
        (
            if cols > 0 { cols } else { DEFAULT_PTY_COLS },
            if rows > 0 { rows } else { DEFAULT_PTY_ROWS },
        )
    }

    fn sync_home_dir_hints(&self, cx: &mut Context<Self>) {
        let home = self.home_dir.clone();
        let primary = self.tab_container.read(cx).primary_terminal().clone();
        primary.update(cx, |term, _| term.set_home_dir_hint(home.clone()));
        for term in self.manual_terminals.values() {
            term.update(cx, |t, _| t.set_home_dir_hint(home.clone()));
        }
        for entry in self.open_files.values() {
            if let FileViewerEntity::Markdown(md_view) = &entry.viewer {
                md_view.update(cx, |md, _| md.set_home_dir(home.clone()));
            }
        }
    }

    fn open_new_window(
        &self,
        host_id: HostId,
        initial_session_id: Option<String>,
        cx: &mut App,
    ) {
        self.sync_state_to_globals(cx);
        if cx.has_global::<WindowLauncherGlobal>() {
            let launcher = cx.global::<WindowLauncherGlobal>().open_window.clone();
            launcher(host_id, initial_session_id, cx);
        }
    }

    // -------------------------------------------------------------------------
    // Host Lifecycle: Local bootstrap, SSH pre-handshake, Disconnect recovery
    // -------------------------------------------------------------------------

    fn bootstrap_current_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let generation = self.host_generation;
        self.ssh_disconnected_banner = None;
        self.ssh_reconnected_resume_hint = None;

        if !self.host_id.is_ssh() {
            self.set_connection_status(ConnectionStatus::Connected, cx);
            self.spawn_primary_shell_pty(None, window, cx);
            self.fetch_home_and_sessions(window, cx);
            self.rebuild_local_fs_watcher(window, cx);
            return;
        }

        // SSH Host: probe ControlMaster first; if not connected, launch visible interactive
        // handshake in Tab 1 so user can complete fingerprint / password / 2FA (GEMINI.md §4.3).
        self.set_connection_status(ConnectionStatus::Connecting, cx);
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);

        cx.spawn_in(window, async move |this, cx| {
            let check = tokio
                .spawn(async move { backend.check_connection().await })
                .await
                .unwrap_or(Ok(false));
            let is_connected = check.unwrap_or(false);
            let _ = this.update_in(cx, |view, window, cx| {
                if view.host_generation != generation {
                    return;
                }
                if is_connected {
                    view.on_ssh_connected(true, window, cx);
                } else {
                    view.start_ssh_interactive_handshake(window, cx);
                }
            });
        })
        .detach();
    }

    fn start_ssh_interactive_handshake(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);

        self._ssh_handshake_task = None;
        self.primary_pty_attached = false;
        self.handshake_pty_attached = false;
        self.set_connection_status(ConnectionStatus::Connecting, cx);
        self.tab_container.update(cx, |tc, cx| {
            tc.activate_index(1, cx);
            tc.set_primary_title(format!("ssh · {}", self.host_id.display_label()), cx);
        });
        let primary_focus = self
            .tab_container
            .read(cx)
            .primary_terminal()
            .read(cx)
            .focus_handle(cx);
        window.focus(&primary_focus);

        // Spawn visible handshake PTY in Tab 1
        {
            let backend = backend.clone();
            let tokio = tokio.clone();
            let (cols, rows) = self.primary_terminal_dimensions(cx);
            cx.spawn_in(window, async move |this, cx| {
                let res = tokio
                    .spawn(async move { backend.spawn_handshake_pty(cols, rows).await })
                    .await;
                let _ = this.update_in(cx, |view, window, cx| {
                    if view.host_generation != generation {
                        return;
                    }
                    match res {
                        Ok(Ok(pty)) => {
                            let primary = view.tab_container.read(cx).primary_terminal().clone();
                            let home_hint = view.home_dir.clone();
                            primary.update(cx, |term, cx| {
                                term.set_home_dir_hint(home_hint);
                                term.attach_pty(pty, cx);
                            });
                            view.primary_pty_attached = true;
                            view.handshake_pty_attached = true;
                            view.maybe_attach_initial_session(window, cx);
                        }
                        Ok(Err(err)) => {
                            view.mark_ssh_disconnected(format!("SSH 握手启动失败: {err}"), cx);
                        }
                        Err(join_err) => {
                            view.mark_ssh_disconnected(format!("SSH 握手任务异常: {join_err}"), cx);
                        }
                    }
                });
            })
            .detach();
        }

        // Poll `ssh -O check` every 500ms until ControlMaster socket becomes active,
        // stopping immediately if disconnected or if the handshake PTY exits without connecting.
        self._ssh_handshake_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;

                let check_res = {
                    let backend = backend.clone();
                    tokio
                        .spawn(async move { backend.check_connection().await })
                        .await
                };

                let connected = matches!(check_res, Ok(Ok(true)));
                let keep_polling = this
                    .update_in(cx, |view, window, cx| {
                        if view.host_generation != generation || !view.host_id.is_ssh() {
                            return false;
                        }
                        if connected {
                            // Handshake PTY in Tab 1 is already a live interactive login shell!
                            view.on_ssh_connected(false, window, cx);
                            return false;
                        }
                        if !matches!(view.connection_status, ConnectionStatus::Connecting) {
                            return false;
                        }
                        let primary_alive = view
                            .tab_container
                            .read(cx)
                            .primary_terminal()
                            .read(cx)
                            .is_pty_alive();
                        if view.handshake_pty_attached && !primary_alive {
                            view.mark_ssh_disconnected("SSH 握手失败或连接已关闭".to_string(), cx);
                            return false;
                        }
                        true
                    })
                    .unwrap_or(false);

                if !keep_polling {
                    break;
                }
            }
        }));
    }

    fn on_ssh_connected(
        &mut self,
        spawn_primary_pty: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._ssh_handshake_task = None;
        self.handshake_pty_attached = false;
        self.ssh_disconnected_banner = None;
        self.set_connection_status(ConnectionStatus::Connected, cx);
        self.tab_container.update(cx, |tc, cx| {
            let label = self
                .active_session_title
                .as_deref()
                .map(|t| format!("agy · {t}"))
                .unwrap_or_else(|| "agy · Terminal".to_string());
            tc.set_primary_title(label, cx);
        });

        if spawn_primary_pty {
            self.spawn_primary_shell_pty(None, window, cx);
        } else {
            self.maybe_attach_initial_session(window, cx);
        }

        if let Some(prev_session) = self.reconnect_resume_session_id.clone() {
            self.ssh_reconnected_resume_hint = Some(prev_session);
        }

        self.fetch_home_and_sessions(window, cx);
        self.start_ssh_brain_polling(window, cx);
        cx.notify();
    }

    fn mark_ssh_disconnected(&mut self, reason: String, cx: &mut Context<Self>) {
        if !self.host_id.is_ssh() {
            return;
        }
        self._ssh_handshake_task = None;
        self.handshake_pty_attached = false;
        if self.attached_session_id.is_some() {
            self.reconnect_resume_session_id = self.attached_session_id.clone();
        }
        self.ssh_reconnected_resume_hint = None;
        self.ssh_disconnected_banner = Some(reason.clone());
        self.set_connection_status(ConnectionStatus::Disconnected(Some(reason)), cx);
        // NOTE: Keep all open file tabs and their cached viewer contents intact per GEMINI.md §4.3!
        cx.notify();
    }

    /// Dispatches `initial_attach_session_id` (e.g., from `Cmd+Click` / open-in-new-window)
    /// strictly after Tab 1's PTY is attached and live (and SSH is connected when remote).
    fn maybe_attach_initial_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let primary_alive = self
            .tab_container
            .read(cx)
            .primary_terminal()
            .read(cx)
            .is_pty_alive();
        let is_connected = matches!(self.connection_status, ConnectionStatus::Connected);
        if !should_dispatch_initial_attach(
            self.initial_attach_session_id.is_some(),
            self.primary_pty_attached,
            primary_alive,
            self.host_id.is_ssh(),
            is_connected,
        ) {
            return;
        }
        if let Some(target_id) = self.initial_attach_session_id.take() {
            self.attach_session_to_primary(target_id, false, window, cx);
        }
    }

    fn set_connection_status(&mut self, status: ConnectionStatus, cx: &mut Context<Self>) {
        self.connection_status = status.clone();
        self.sessions_sidebar.update(cx, |s, cx| {
            s.set_host_status(self.host_id.clone(), status, cx);
        });
    }

    fn spawn_primary_shell_pty(
        &mut self,
        initial_cwd: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);
        let cwd_for_hint = initial_cwd.clone();
        let (cols, rows) = self.primary_terminal_dimensions(cx);

        cx.spawn_in(window, async move |this, cx| {
            let res = tokio
                .spawn(async move {
                    backend
                        .spawn_shell_pty(initial_cwd.as_deref(), cols, rows)
                        .await
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if view.host_generation != generation {
                    return;
                }
                match res {
                    Ok(Ok(pty)) => {
                        let primary = view.tab_container.read(cx).primary_terminal().clone();
                        let home_hint = view.home_dir.clone();
                        primary.update(cx, |term, cx| {
                            term.set_cwd_hint(cwd_for_hint);
                            term.set_home_dir_hint(home_hint);
                            term.attach_pty(pty, cx);
                        });
                        view.primary_pty_attached = true;
                        // If window was opened with a target session (Cmd+Click / New Window), attach now!
                        view.maybe_attach_initial_session(window, cx);
                    }
                    Ok(Err(BackendError::SshDisconnected(msg))) => {
                        view.mark_ssh_disconnected(msg, cx);
                    }
                    Ok(Err(err)) => {
                        view.show_toast(format!("启动终端失败: {err}"), true, window, cx);
                    }
                    Err(join_err) => {
                        view.show_toast(format!("终端任务异常: {join_err}"), true, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn fetch_home_and_sessions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);
        let host_id = self.host_id.clone();

        self.sessions_sidebar
            .update(cx, |s, cx| s.set_loading(true, cx));

        cx.spawn_in(window, async move |this, cx| {
            let backend_home = backend.clone();
            let backend_list = backend.clone();
            let backend_projects = backend.clone();
            let (home_res, list_res, discovered_projects) = tokio
                .spawn(async move {
                    let projects_fut = async move {
                        match tokio::time::timeout(
                            Duration::from_secs(2),
                            backend_projects.read_conversation_projects(),
                        )
                        .await
                        {
                            Ok(map) => map,
                            Err(_) => {
                                tracing::debug!(
                                    "timed out reading conversation_summaries.db after 2s; skipping auto-bind"
                                );
                                std::collections::BTreeMap::new()
                            }
                        }
                    };
                    let (h, l, p) = tokio::join!(
                        backend_home.home_dir(),
                        backend_list.list_conversations(),
                        projects_fut
                    );
                    (h, l, p)
                })
                .await
                .unwrap_or_else(|e| {
                    (
                        Err(BackendError::Other(e.to_string())),
                        Err(BackendError::Other(e.to_string())),
                        std::collections::BTreeMap::new(),
                    )
                });

            let _ = this.update_in(cx, |view, window, cx| {
                if view.host_generation != generation {
                    return;
                }
                if let Ok(home) = home_res {
                    view.home_dir = Some(home.clone());
                    view.sessions_sidebar
                        .update(cx, |s, cx| s.set_home_dir(Some(home), cx));
                    view.sync_home_dir_hints(cx);
                }

                match list_res {
                    Ok(list) => {
                        if !discovered_projects.is_empty() {
                            let known_ids: HashSet<String> =
                                list.iter().map(|c| c.id.clone()).collect();
                            let bound_count = view.state.apply_discovered_session_projects(
                                &view.host_id,
                                &discovered_projects,
                                Some(&known_ids),
                            );
                            if bound_count > 0 {
                                view.persist_state_now(cx);
                            }
                        }
                        view.raw_conversations = list;
                        view.sessions_sidebar
                            .update(cx, |s, cx| s.set_error(None, cx));
                        view.rebuild_session_items(cx);

                        // Refresh Tab 1 and window title once real session titles arrive
                        // (fixes UUID fallback on new-window attach & stale title after pending promotion).
                        if view.pending_session.is_none() {
                            if let Some(attached_id) = view.attached_session_id.clone() {
                                let title = view.session_title_for(&attached_id);
                                view.tab_container.update(cx, |tc, cx| {
                                    tc.set_primary_title(format!("agy · {title}"), cx);
                                });
                                view.update_window_title(Some(title), window, cx);
                            }
                        }

                        // Auto-select first session for browsing if none selected yet
                        if view.browsing_session_id.is_none() {
                            if let Some(first_id) = view
                                .initial_attach_session_id
                                .clone()
                                .or_else(|| view.raw_conversations.first().map(|c| c.id.clone()))
                            {
                                view.select_browsing_session(first_id, window, cx);
                            }
                        } else {
                            view.sync_files_sidebar_context(window, cx);
                            view.rebuild_local_fs_watcher(window, cx);
                        }

                        // Only dispatch pending initial attach if Tab 1 PTY is already live & ready.
                        view.maybe_attach_initial_session(window, cx);
                    }
                    Err(BackendError::AgyNotFound { host, hint }) => {
                        let guidance = format_agy_not_found_guidance(&host_id, &host, &hint);
                        view.sessions_sidebar
                            .update(cx, |s, cx| s.set_error(Some(guidance), cx));
                    }
                    Err(BackendError::SshDisconnected(msg)) => {
                        view.mark_ssh_disconnected(msg, cx);
                        view.sessions_sidebar
                            .update(cx, |s, cx| s.set_loading(false, cx));
                    }
                    Err(err) => {
                        view.sessions_sidebar
                            .update(cx, |s, cx| s.set_error(Some(err.to_string()), cx));
                    }
                }
            });
        })
        .detach();
    }

    fn rebuild_session_items(&mut self, cx: &mut Context<Self>) {
        let pinned_ids: HashSet<String> = self
            .raw_conversations
            .iter()
            .filter(|c| {
                self.state
                    .get_session(&self.host_id, &c.id)
                    .is_some_and(|m| m.pinned)
            })
            .map(|c| c.id.clone())
            .collect();

        let mut sorted = self.raw_conversations.clone();
        sort_conversations(&mut sorted, &pinned_ids);

        let mut items = Vec::with_capacity(sorted.len() + 1);
        if let Some(pending) = &self.pending_session {
            items.push(SessionViewItem {
                id: PENDING_SESSION_UI_ID.to_string(),
                title: "新建会话（等待首轮对话...）".to_string(),
                size_display: String::new(),
                modified_display: String::new(),
                status: ConversationStatus::Running,
                project_dir: Some(pending.project_dir.clone()),
                extra_dirs: pending.extra_dirs.clone(),
                pinned: false,
                is_attached: true,
                is_browsing: self.browsing_session_id.as_deref() == Some(PENDING_SESSION_UI_ID),
                is_pending: true,
            });
        }

        for conv in sorted {
            let meta = self.state.get_session(&self.host_id, &conv.id);
            let is_attached = self.pending_session.is_none()
                && self.attached_session_id.as_deref() == Some(conv.id.as_str());
            let is_browsing = self.browsing_session_id.as_deref() == Some(conv.id.as_str());
            items.push(SessionViewItem {
                id: conv.id,
                title: conv.title,
                size_display: conv.size_display,
                modified_display: conv.modified_display,
                status: conv.status,
                project_dir: meta.and_then(|m| m.project_dir.clone()),
                extra_dirs: meta.map(|m| m.extra_dirs.clone()).unwrap_or_default(),
                pinned: meta.is_some_and(|m| m.pinned),
                is_attached,
                is_browsing,
                is_pending: false,
            });
        }

        self.sessions_sidebar
            .update(cx, |s, cx| s.set_sessions(items, cx));
    }

    // -------------------------------------------------------------------------
    // Host Switching (with Anti-Kill Guard per GEMINI.md §3.3)
    // -------------------------------------------------------------------------

    fn request_switch_host(&mut self, target: HostId, window: &mut Window, cx: &mut Context<Self>) {
        self.host_switcher_popover = None;
        if target == self.host_id {
            cx.notify();
            return;
        }
        if self.has_active_terminals_for_host_switch(cx) {
            self.modal = Some(WorkspaceModal::HostSwitchGuard { target });
            cx.notify();
        } else {
            self.perform_switch_host_in_place(target, window, cx);
        }
    }

    fn perform_switch_host_in_place(
        &mut self,
        target: HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.modal = None;
        self.host_switcher_popover = None;
        self.app_menu_open = false;
        self.session_context_menu = None;

        // Cancel background polling & watcher tasks from old host
        self._ssh_handshake_task = None;
        self._ssh_brain_poll_task = None;
        self._pending_discovery_task = None;
        self._fs_watch_task = None;

        // Kill all old PTYs, clear ALL old-host file tabs & LRU cache (avoid Local/SSH confusion!)
        self.kill_all_ptys(cx);
        self.open_files.clear();
        self.file_cache.clear();

        self.host_generation = self.host_generation.wrapping_add(1);
        self.host_id = target.clone();
        self.backend = build_backend(&target, &self.config, self.inherited_path.clone());
        self.home_dir = None;
        self.raw_conversations.clear();
        self.browsing_session_id = None;
        self.attached_session_id = None;
        self.pending_session = None;
        self.reconnect_resume_session_id = None;
        self.ssh_disconnected_banner = None;
        self.ssh_reconnected_resume_hint = None;

        if let HostId::Ssh(alias) = &target {
            self.state.record_recent_ssh_target(alias.clone());
        }
        self.state.last_host = target.storage_key();
        self.schedule_state_save(window, cx);

        // Reset TabContainer in place: remove old file tabs, update HostId on Tab 1, and clear screen
        let target_for_tc = target.clone();
        self.tab_container.update(cx, |tc, cx| {
            tc.remove_file_tabs(cx);
            tc.set_host_id(target_for_tc, cx);
            tc.set_primary_title("agy · Terminal", cx);
            tc.activate_index_and_focus(1, window, cx);
            tc.primary_terminal().update(cx, |term, cx| {
                term.set_cwd_hint(None);
                term.set_home_dir_hint(None);
                term.reset_terminal(cx);
            });
        });

        let ssh_hosts = load_ssh_hosts();
        self.sessions_sidebar.update(cx, |s, cx| {
            s.set_ssh_hosts(ssh_hosts, cx);
            s.set_home_dir(None, cx);
            s.set_sessions(Vec::new(), cx);
            s.set_error(None, cx);
        });
        self.files_sidebar.update(cx, |f, cx| {
            f.set_host_context(target.clone(), None, false, cx);
            f.set_browsing_context(None, false, None, Vec::new(), cx);
            f.set_brain_listing(None, cx);
            f.set_project_listing(None, cx);
        });

        self.update_window_title(None, window, cx);
        self.bootstrap_current_host(window, cx);
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // Column 1 & 2 Session Semantics (Click=Browse vs Double-Click=Attach)
    // -------------------------------------------------------------------------

    fn select_browsing_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.browsing_session_id = Some(session_id);
        self.rebuild_session_items(cx);
        self.sync_files_sidebar_context(window, cx);
        self.rebuild_local_fs_watcher(window, cx);
    }

    fn sync_files_sidebar_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(browsing_id) = self.browsing_session_id.clone() else {
            self.files_sidebar.update(cx, |f, cx| {
                f.set_host_context(self.host_id.clone(), None, false, cx);
                f.set_browsing_context(None, false, None, Vec::new(), cx);
            });
            return;
        };

        if browsing_id == PENDING_SESSION_UI_ID {
            let (project_roots, title) = if let Some(pending) = &self.pending_session {
                let mut roots = vec![pending.project_dir.clone()];
                roots.extend(pending.extra_dirs.clone());
                (roots, "新建会话".to_string())
            } else {
                (Vec::new(), "新建会话".to_string())
            };
            self.files_sidebar.update(cx, |f, cx| {
                f.set_host_context(self.host_id.clone(), Some(browsing_id), true, cx);
                f.set_browsing_context(Some(title), false, None, project_roots.clone(), cx);
            });
            for root in project_roots {
                self.load_directory(root, window, cx);
            }
            return;
        }

        let title = self.session_title_for(&browsing_id);
        let show_attach = self.attached_session_id.as_deref() != Some(browsing_id.as_str())
            || self.pending_session.is_some();

        let brain_root = self
            .home_dir
            .as_deref()
            .map(|h| brain_dir_for(h, &browsing_id));

        let mut project_roots = Vec::new();
        if let Some(meta) = self.state.get_session(&self.host_id, &browsing_id) {
            if let Some(dir) = meta.project_dir.as_deref().filter(|s| !s.trim().is_empty()) {
                project_roots.push(dir.to_string());
            }
            for extra in &meta.extra_dirs {
                if !extra.trim().is_empty() && !project_roots.contains(extra) {
                    project_roots.push(extra.clone());
                }
            }
        }

        self.files_sidebar.update(cx, |f, cx| {
            f.set_host_context(self.host_id.clone(), Some(browsing_id), false, cx);
            f.set_browsing_context(
                Some(title),
                show_attach,
                brain_root.clone(),
                project_roots.clone(),
                cx,
            );
        });

        if let Some(br) = brain_root {
            self.load_brain_directory(br, window, cx);
        }
        for root in project_roots {
            self.load_directory(root, window, cx);
        }
    }

    fn session_title_for(&self, session_id: &str) -> String {
        self.raw_conversations
            .iter()
            .find(|c| c.id == session_id)
            .map(|c| {
                if c.title.trim().is_empty() {
                    c.id.chars().take(8).collect()
                } else {
                    c.title.clone()
                }
            })
            .unwrap_or_else(|| session_id.chars().take(8).collect())
    }

    fn request_attach_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if session_id == PENDING_SESSION_UI_ID {
            self.focus_primary_terminal(window, cx);
            return;
        }
        // Step 1: Check Tab 1 active state (anti-kill guard per GEMINI.md §5.3)
        if self.is_primary_terminal_busy(cx) {
            let session_title = self.session_title_for(&session_id);
            self.modal = Some(WorkspaceModal::AttachSessionGuard {
                session_id,
                session_title,
            });
            cx.notify();
            return;
        }
        self.attach_session_to_primary(session_id, false, window, cx);
    }

    fn attach_session_to_primary(
        &mut self,
        session_id: String,
        interrupt_first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Step 2: Check project_dir binding; if unbound, show lightweight directory selector
        let bound_dir = self
            .state
            .get_session(&self.host_id, &session_id)
            .and_then(|m| m.project_dir.clone())
            .filter(|d| !d.trim().is_empty());

        if bound_dir.is_none() {
            let session_title = self.session_title_for(&session_id);
            self.open_bind_project_modal(
                session_id,
                session_title,
                true,
                interrupt_first,
                window,
                cx,
            );
            return;
        }

        let extra_dirs = self
            .state
            .get_session(&self.host_id, &session_id)
            .map(|m| m.extra_dirs.clone())
            .unwrap_or_default();

        self.execute_resume_in_primary(
            session_id,
            bound_dir,
            extra_dirs,
            interrupt_first,
            window,
            cx,
        );
    }

    fn execute_resume_in_primary(
        &mut self,
        session_id: String,
        project_dir: Option<String>,
        extra_dirs: Vec<String>,
        interrupt_first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.modal = None;
        self.pending_session = None;
        self._pending_discovery_task = None;
        self.ssh_reconnected_resume_hint = None;

        let agy_bin = self.config.agy_binary_for(&self.host_id).to_string();
        let cmd = build_resume_command(
            &agy_bin,
            &session_id,
            project_dir.as_deref(),
            &extra_dirs,
        );

        let title = self.session_title_for(&session_id);
        self.attached_session_id = Some(session_id.clone());
        self.browsing_session_id = Some(session_id.clone());
        self.state.touch_session(&self.host_id, &session_id);
        self.schedule_state_save(window, cx);

        self.tab_container.update(cx, |tc, cx| {
            tc.set_primary_title(format!("agy · {title}"), cx);
            tc.activate_index(1, cx);
        });
        self.update_window_title(Some(title), window, cx);
        self.rebuild_session_items(cx);
        self.sync_files_sidebar_context(window, cx);
        self.rebuild_local_fs_watcher(window, cx);
        self.focus_primary_terminal(window, cx);

        self.dispatch_command_to_primary(cmd, project_dir, interrupt_first, window, cx);
    }

    fn dispatch_command_to_primary(
        &mut self,
        command: String,
        cwd_hint: Option<String>,
        restart_pty_first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let primary = self.tab_container.read(cx).primary_terminal().clone();
        primary.update(cx, |term, _| term.set_cwd_hint(cwd_hint.clone()));

        if !restart_pty_first {
            if let Err(err) = primary.read(cx).write_command(&command) {
                self.show_toast(format!("向主终端发送命令失败: {err}"), true, window, cx);
            }
            return;
        }

        // Interrupt-and-switch: send Ctrl-C, cleanly recycle Tab 1 PTY, and reset terminal grid so
        // no half-finished TUI state lingers, then launch the target command in the fresh login shell.
        self.primary_pty_attached = false;
        primary.update(cx, |term, cx| {
            let _ = term.send_interrupt();
            term.kill_pty();
            term.reset_terminal(cx);
        });
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);
        let (cols, rows) = self.primary_terminal_dimensions(cx);

        cx.spawn_in(window, async move |this, cx| {
            let cwd_spawn = cwd_hint.clone();
            let res = tokio
                .spawn(async move {
                    backend
                        .spawn_shell_pty(cwd_spawn.as_deref(), cols, rows)
                        .await
                })
                .await;

            let attached = this
                .update_in(cx, |view, window, cx| {
                    if view.host_generation != generation {
                        return false;
                    }
                    match res {
                        Ok(Ok(pty)) => {
                            let primary = view.tab_container.read(cx).primary_terminal().clone();
                            let home_hint = view.home_dir.clone();
                            primary.update(cx, |term, cx| {
                                term.set_cwd_hint(cwd_hint);
                                term.set_home_dir_hint(home_hint);
                                term.attach_pty(pty, cx);
                            });
                            view.primary_pty_attached = true;
                            true
                        }
                        Ok(Err(BackendError::SshDisconnected(msg))) => {
                            view.mark_ssh_disconnected(msg, cx);
                            false
                        }
                        Ok(Err(err)) => {
                            view.show_toast(format!("重建主终端失败: {err}"), true, window, cx);
                            false
                        }
                        Err(e) => {
                            view.show_toast(format!("重建主终端异常: {e}"), true, window, cx);
                            false
                        }
                    }
                })
                .unwrap_or(false);

            if !attached {
                return;
            }

            // Give the login shell a brief moment to initialize before writing the launch command
            cx.background_executor()
                .timer(Duration::from_millis(160))
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if view.host_generation != generation {
                    return;
                }
                let primary = view.tab_container.read(cx).primary_terminal().clone();
                if let Err(err) = primary.read(cx).write_command(&command) {
                    view.show_toast(format!("发送命令失败: {err}"), true, window, cx);
                }
            });
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // + New Session & Pending Session ID Auto-Discovery (GEMINI.md §5.4)
    // -------------------------------------------------------------------------

    fn open_new_session_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.host_switcher_popover = None;
        self.app_menu_open = false;
        self.session_context_menu = None;
        let weak_self = cx.entity().downgrade();
        let default_dir = self.current_context_project_dir();
        let recent_dirs = self.state.recent_dirs_for(&self.host_id).to_vec();
        let host_id = self.host_id.clone();
        let palette = self.palette;

        let on_submit = {
            let weak = weak_self.clone();
            Arc::new(move |opts: AgyLaunchOptions, window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    this.request_start_new_session(opts, window, cx);
                });
            })
        };
        let on_cancel = {
            let weak = weak_self;
            Arc::new(move |_window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| {
                    this.modal = None;
                    cx.notify();
                });
            })
        };

        let dlg = cx.new(|cx| {
            NewSessionDialogView::new(
                host_id,
                default_dir,
                recent_dirs,
                palette,
                on_submit,
                on_cancel,
                window,
                cx,
            )
        });
        self.modal = Some(WorkspaceModal::NewSession(dlg));
        cx.notify();
    }

    fn request_start_new_session(
        &mut self,
        options: AgyLaunchOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_primary_terminal_busy(cx) {
            self.modal = Some(WorkspaceModal::StartNewSessionGuard { options });
            cx.notify();
            return;
        }
        self.execute_start_new_session(options, false, window, cx);
    }

    fn execute_start_new_session(
        &mut self,
        options: AgyLaunchOptions,
        interrupt_first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.modal = None;
        let project_dir = options.project_dir.clone().unwrap_or_default();
        let extra_dirs = options.add_dirs.clone();
        if !project_dir.is_empty() {
            self.state
                .record_recent_dir(&self.host_id, project_dir.clone());
            self.schedule_state_save(window, cx);
        }

        let baseline_ids: HashSet<String> = self
            .raw_conversations
            .iter()
            .map(|c| c.id.clone())
            .collect();
        self.pending_session = Some(PendingSessionTracker::new(
            baseline_ids,
            project_dir.clone(),
            extra_dirs,
        ));
        self.attached_session_id = None;
        self.browsing_session_id = Some(PENDING_SESSION_UI_ID.to_string());

        let agy_bin = self.config.agy_binary_for(&self.host_id).to_string();
        let cmd = build_new_session_command(&agy_bin, &options);

        self.tab_container.update(cx, |tc, cx| {
            tc.set_primary_title("agy · 新建会话", cx);
            tc.activate_index(1, cx);
        });
        self.update_window_title(Some("新建会话".to_string()), window, cx);
        self.rebuild_session_items(cx);
        self.sync_files_sidebar_context(window, cx);
        self.rebuild_local_fs_watcher(window, cx);
        self.focus_primary_terminal(window, cx);

        self.dispatch_command_to_primary(cmd, Some(project_dir), interrupt_first, window, cx);
        self.start_pending_session_discovery(window, cx);
    }

    fn start_pending_session_discovery(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);

        // Poll `agy conversations list --limit 5 --sort age` every 2s until the new ID appears
        self._pending_discovery_task = Some(cx.spawn_in(window, async move |this, cx| {
            for _ in 0..450 {
                cx.background_executor()
                    .timer(Duration::from_secs(2))
                    .await;

                let list_res = {
                    let backend = backend.clone();
                    tokio
                        .spawn(async move { backend.list_conversations_limited(5).await })
                        .await
                };

                let keep_going = this
                    .update_in(cx, |view, window, cx| {
                        if view.host_generation != generation {
                            return false;
                        }
                        let Some(tracker) = &view.pending_session else {
                            return false;
                        };
                        if let Ok(Ok(recent_list)) = list_res {
                            if let Some(new_id) = tracker.detect_from_list(&recent_list) {
                                view.promote_pending_session(new_id, window, cx);
                                return false;
                            }
                        }
                        true
                    })
                    .unwrap_or(false);

                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn promote_pending_session(
        &mut self,
        new_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tracker) = self.pending_session.take() else {
            return;
        };
        self._pending_discovery_task = None;

        info!(conversation_id = %new_id, project = %tracker.project_dir, "promoted pending session");

        self.state.set_session_project(
            &self.host_id,
            &new_id,
            tracker.project_dir.clone(),
            tracker.extra_dirs.clone(),
        );
        self.attached_session_id = Some(new_id.clone());
        self.browsing_session_id = Some(new_id.clone());
        self.schedule_state_save(window, cx);

        self.fetch_home_and_sessions(window, cx);
        self.sync_files_sidebar_context(window, cx);
        self.rebuild_local_fs_watcher(window, cx);
        self.show_toast("已自动关联新会话 ID 与 brain 产物目录", false, window, cx);
    }

    // -------------------------------------------------------------------------
    // Directory Loading, Local FSEvents Watching & SSH Brain Polling
    // -------------------------------------------------------------------------

    fn load_directory(&mut self, dir_path: String, window: &mut Window, cx: &mut Context<Self>) {
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let max_entries = self.config.viewer.max_dir_entries;
        let tokio = self.tokio_handle(cx);
        let path_for_err = dir_path.clone();

        self.files_sidebar
            .update(cx, |f, cx| f.set_dir_loading(dir_path.clone(), true, cx));

        cx.spawn_in(window, async move |this, cx| {
            let res = tokio
                .spawn(async move { backend.list_dir(&dir_path, max_entries).await })
                .await;
            let _ = this.update_in(cx, |view, _window, cx| {
                if view.host_generation != generation {
                    return;
                }
                match res {
                    Ok(Ok(listing)) => {
                        view.files_sidebar
                            .update(cx, |f, cx| f.set_dir_listing(listing, cx));
                    }
                    Ok(Err(BackendError::SshDisconnected(msg))) => {
                        view.files_sidebar.update(cx, |f, cx| {
                            f.set_dir_loading(path_for_err, false, cx);
                        });
                        view.mark_ssh_disconnected(msg, cx);
                    }
                    Ok(Err(err)) => {
                        view.files_sidebar.update(cx, |f, cx| {
                            f.set_dir_error(path_for_err, Some(err.to_string()), cx);
                        });
                    }
                    Err(e) => {
                        view.files_sidebar.update(cx, |f, cx| {
                            f.set_dir_error(path_for_err, Some(e.to_string()), cx);
                        });
                    }
                }
            });
        })
        .detach();
    }

    /// Loads `brain/<id>` softly: missing folder is treated as a gentle empty state, never an error box.
    fn load_brain_directory(
        &mut self,
        brain_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let max_entries = self.config.viewer.max_dir_entries;
        let tokio = self.tokio_handle(cx);
        let path_clone = brain_path.clone();

        self.files_sidebar
            .update(cx, |f, cx| f.set_dir_loading(brain_path.clone(), true, cx));

        cx.spawn_in(window, async move |this, cx| {
            let res = tokio
                .spawn(async move { backend.list_dir(&brain_path, max_entries).await })
                .await;
            let _ = this.update_in(cx, |view, _window, cx| {
                if view.host_generation != generation {
                    return;
                }
                match res {
                    Ok(Ok(listing)) => {
                        view.files_sidebar
                            .update(cx, |f, cx| f.set_dir_listing(listing, cx));
                    }
                    Ok(Err(BackendError::NotFound(_))) => {
                        // Gentle empty state when brain/<id> does not exist yet (GEMINI.md §6.1)
                        view.files_sidebar
                            .update(cx, |f, cx| f.set_brain_listing(None, cx));
                    }
                    Ok(Err(BackendError::SshDisconnected(msg))) => {
                        view.files_sidebar
                            .update(cx, |f, cx| f.set_dir_loading(path_clone, false, cx));
                        view.mark_ssh_disconnected(msg, cx);
                    }
                    Ok(Err(_)) | Err(_) => {
                        view.files_sidebar
                            .update(cx, |f, cx| f.set_brain_listing(None, cx));
                    }
                }
            });
        })
        .detach();
    }

    fn refresh_all_visible_dirs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let brain_root = self.files_sidebar.read(cx).brain_root().map(str::to_string);
        let dirs = self.files_sidebar.read(cx).expanded_dirs();
        for dir in dirs {
            if brain_root.as_deref() == Some(dir.as_str()) {
                self.load_brain_directory(dir, window, cx);
            } else {
                self.load_directory(dir, window, cx);
            }
        }
    }

    /// Subscribes to macOS FSEvents via `LocalBackend::watch_paths` for all expanded directories,
    /// `brain/<id>`, and all currently open file tabs (GEMINI.md §6.2 & §8.2).
    fn rebuild_local_fs_watcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.host_id.is_ssh() {
            self._fs_watch_task = None;
            return;
        }

        let mut watch_paths: Vec<String> = self.files_sidebar.read(cx).expanded_dirs();
        for entry in self.open_files.values() {
            if !watch_paths.contains(&entry.path) {
                watch_paths.push(entry.path.clone());
            }
            if let Some(parent) = Path::new(&entry.path).parent().and_then(|p| p.to_str()) {
                let ps = parent.to_string();
                if !watch_paths.contains(&ps) {
                    watch_paths.push(ps);
                }
            }
        }
        // Also watch parent `~/.gemini/antigravity-cli/brain` when a Pending Session awaits UUID creation
        if self.pending_session.is_some() {
            if let Some(home) = &self.home_dir {
                let brain_parent = format!("{}/.gemini/antigravity-cli/brain", home.trim_end_matches('/'));
                if !watch_paths.contains(&brain_parent) {
                    watch_paths.push(brain_parent);
                }
            }
        }

        if watch_paths.is_empty() {
            self._fs_watch_task = None;
            return;
        }

        let rx = match self.backend.watch_paths(&watch_paths) {
            Ok(Some(rx)) => rx,
            Ok(None) => return,
            Err(err) => {
                debug!("local FSEvents watch setup skipped: {err}");
                return;
            }
        };

        let generation = self.host_generation;
        let tokio = self.tokio_handle(cx);

        self._fs_watch_task = Some(cx.spawn_in(window, async move |this, cx| {
            let mut rx = rx;
            loop {
                // Wait for first event inside Tokio runtime, then debounce 200ms collecting bursts
                let batch = tokio
                    .spawn(async move {
                        let first = rx.recv().await?;
                        let mut events = vec![first];
                        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
                        while let Ok(Some(ev)) =
                            tokio::time::timeout_at(deadline, rx.recv()).await
                        {
                            events.push(ev);
                        }
                        Some((events, rx))
                    })
                    .await;

                let Ok(Some((events, returned_rx))) = batch else {
                    break;
                };
                rx = returned_rx;

                let keep = this
                    .update_in(cx, |view, window, cx| {
                        if view.host_generation != generation {
                            return false;
                        }
                        view.handle_local_fs_events(events, window, cx);
                        true
                    })
                    .unwrap_or(false);

                if !keep {
                    break;
                }
            }
        }));
    }

    fn handle_local_fs_events(
        &mut self,
        events: Vec<FsWatchEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut changed_paths: HashSet<String> = HashSet::new();
        for ev in events {
            match ev {
                FsWatchEvent::Changed(p)
                | FsWatchEvent::Created(p)
                | FsWatchEvent::Removed(p)
                | FsWatchEvent::Rescan(p) => {
                    changed_paths.insert(p);
                }
            }
        }
        if changed_paths.is_empty() {
            return;
        }

        // 1. Check if a new brain/<uuid> directory was created for a pending session
        if let Some(tracker) = &self.pending_session {
            let mut detected_id = None;
            for p in &changed_paths {
                if let Some(id) = tracker.detect_from_osc8_uri(p) {
                    detected_id = Some(id);
                    break;
                }
            }
            if let Some(new_id) = detected_id {
                self.promote_pending_session(new_id, window, cx);
            }
        }

        // 2. Refresh affected expanded directories in Column 2
        let brain_root = self.files_sidebar.read(cx).brain_root().map(str::to_string);
        let expanded = self.files_sidebar.read(cx).expanded_dirs();
        for dir in expanded {
            let affected = changed_paths.iter().any(|p| {
                p == &dir
                    || Path::new(p)
                        .parent()
                        .and_then(|par| par.to_str())
                        .is_some_and(|par| par == dir)
            });
            if affected {
                if brain_root.as_deref() == Some(dir.as_str()) {
                    self.load_brain_directory(dir, window, cx);
                } else {
                    self.load_directory(dir, window, cx);
                }
            }
        }

        // 3. Auto-reload any open read-only file tabs whose path changed on disk (GEMINI.md §8.2)
        for p in &changed_paths {
            self.file_cache.invalidate(p);
        }
        let matching_tabs: Vec<(TabId, bool)> = self
            .open_files
            .iter()
            .filter(|(_, entry)| {
                if !changed_paths.contains(&entry.path) {
                    return false;
                }
                let is_dirty = match &entry.viewer {
                    FileViewerEntity::Markdown(v) => v.read(cx).is_dirty(),
                    FileViewerEntity::Code(v) => v.read(cx).is_dirty(),
                    FileViewerEntity::Image(_) => false,
                };
                !is_dirty
            })
            .map(|(tab_id, entry)| (*tab_id, entry.loaded_full))
            .collect();

        for (tab_id, load_full) in matching_tabs {
            self.reload_open_file_tab(tab_id, load_full, window, cx);
        }
    }

    /// Low-frequency polling of SSH expanded `brain/<id>` (paused while window is unfocused, GEMINI.md §6.2).
    fn start_ssh_brain_polling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.host_id.is_ssh() {
            self._ssh_brain_poll_task = None;
            return;
        }
        let interval_secs = self.config.ssh.brain_poll_interval_secs.max(2);
        let generation = self.host_generation;

        self._ssh_brain_poll_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(interval_secs))
                    .await;

                let keep = this
                    .update_in(cx, |view, window, cx| {
                        if view.host_generation != generation || !view.host_id.is_ssh() {
                            return false;
                        }
                        if view.window_is_active
                            && matches!(view.connection_status, ConnectionStatus::Connected)
                        {
                            view.poll_ssh_brain_once(window, cx);
                        }
                        true
                    })
                    .unwrap_or(false);

                if !keep {
                    break;
                }
            }
        }));
    }

    fn poll_ssh_brain_once(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.host_id.is_ssh() {
            return;
        }
        let should_poll = self.files_sidebar.read(cx).is_brain_section_expanded();
        if !should_poll {
            return;
        }
        if let Some(brain_root) = self.files_sidebar.read(cx).brain_root().map(str::to_string) {
            self.load_brain_directory(brain_root, window, cx);
        }
    }

    // -------------------------------------------------------------------------
    // File Opening Pipeline, Deduplication, `stat` Guard & Auto-Reload (GEMINI.md §8)
    // -------------------------------------------------------------------------

    fn current_context_project_dir(&self) -> Option<String> {
        if let Some(pending) = &self.pending_session {
            return Some(pending.project_dir.clone());
        }
        let id = self
            .browsing_session_id
            .as_deref()
            .or(self.attached_session_id.as_deref())?;
        self.state
            .get_session(&self.host_id, id)
            .and_then(|m| m.project_dir.clone())
    }

    fn open_file(&mut self, req: OpenFileRequest, window: &mut Window, cx: &mut Context<Self>) {
        let base_dir = self.current_context_project_dir();
        let resolved_path = resolve_file_path(
            &req.path,
            base_dir.as_deref(),
            self.home_dir.as_deref(),
        );

        // Opportunistic Pending Session ID discovery from OSC 8 / clicked `brain/<uuid>` links!
        if let Some(tracker) = &self.pending_session {
            if let Some(new_id) = tracker.detect_from_osc8_uri(&resolved_path) {
                self.promote_pending_session(new_id, window, cx);
            }
        }

        // 1. Same-path deduplication (GEMINI.md §6.3 & §7.3)
        if let Some(existing_id) = self.tab_container.read(cx).find_file_tab(&resolved_path) {
            self.tab_container
                .update(cx, |tc, cx| tc.activate_tab_and_focus(existing_id, window, cx));
            self.files_sidebar
                .update(cx, |f, cx| f.set_selected_file(Some(resolved_path), cx));
            if let Some(entry) = self.open_files.get(&existing_id).cloned() {
                if req.line_start.is_some() {
                    match &entry.viewer {
                        FileViewerEntity::Code(code_view) => {
                            code_view.update(cx, |v, cx| {
                                v.jump_to_line(req.line_start, req.line_end, cx);
                            });
                        }
                        FileViewerEntity::Markdown(md_view) => {
                            md_view.update(cx, |v, cx| {
                                v.jump_to_line(req.line_start, req.line_end, cx);
                            });
                        }
                        FileViewerEntity::Image(_) => {}
                    }
                }
                if self.host_id.is_ssh() {
                    self.check_ssh_file_mtime(existing_id, window, cx);
                }
            }
            return;
        }

        // 2. Pre-open `stat_file` guard (Image / Binary / >2MB head preview / Markdown / Code)
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);
        let stat_path = resolved_path.clone();
        let normalized_req = OpenFileRequest::with_lines(
            resolved_path.clone(),
            req.line_start,
            req.line_end,
            req.col,
        );

        cx.spawn_in(window, async move |this, cx| {
            let stat_res = tokio
                .spawn(async move { backend.stat_file(&stat_path).await })
                .await;

            let _ = this.update_in(cx, |view, window, cx| {
                if view.host_generation != generation {
                    return;
                }
                match stat_res {
                    Ok(Ok(meta)) => {
                        if meta.is_dir || meta.kind == FileKind::Directory {
                            view.show_toast("目录无法作为文件标签页打开", false, window, cx);
                            return;
                        }
                        view.open_statted_file(normalized_req, meta, window, cx);
                    }
                    Ok(Err(BackendError::SshDisconnected(msg))) => {
                        view.mark_ssh_disconnected(msg, cx);
                    }
                    Ok(Err(err)) => {
                        view.open_error_file_tab(&normalized_req, err.to_string(), cx);
                    }
                    Err(e) => {
                        view.open_error_file_tab(&normalized_req, e.to_string(), cx);
                    }
                }
            });
        })
        .detach();
    }

    fn open_error_file_tab(&mut self, req: &OpenFileRequest, error: String, cx: &mut Context<Self>) {
        let palette = self.palette;
        let path = req.path.clone();
        let font_family = self.config.terminal.font_family.clone();
        let font_size = self.config.terminal.font_size;
        let line_height = self.config.terminal.line_height;
        let viewer = cx.new(|cx| {
            let mut v = CodeViewerView::new(path.clone(), palette, cx);
            v.set_font_config(font_family, font_size, line_height, cx);
            v.set_error(error, cx);
            v
        });
        let tab_state = FileTabState::from_request(req, FileKind::Text);
        let descriptor = TabContainerView::make_file_descriptor(req, tab_state);
        let tab_id = descriptor.id;
        let any_view: AnyView = viewer.clone().into();
        self.tab_container
            .update(cx, |tc, cx| tc.push_tab(descriptor, any_view, cx));
        self.open_files.insert(
            tab_id,
            OpenFileEntry {
                path,
                kind: FileKind::Text,
                viewer: FileViewerEntity::Code(viewer),
                last_modified_unix_secs: None,
                last_size_bytes: 0,
                loaded_full: false,
            },
        );
    }

    fn open_statted_file(
        &mut self,
        req: OpenFileRequest,
        meta: agyer_core::fs_guard::FileMeta,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Re-check deduplication in case two clicks raced during async stat
        if let Some(existing_id) = self.tab_container.read(cx).find_file_tab(&req.path) {
            self.tab_container
                .update(cx, |tc, cx| tc.activate_tab(existing_id, cx));
            return;
        }

        let palette = self.palette;
        let weak_self = cx.entity().downgrade();
        let path = req.path.clone();
        let kind = meta.kind;
        let preview_only =
            should_preview_head_only(meta.size_bytes, self.config.max_inline_bytes());
        let max_bytes = if preview_only {
            Some(self.config.preview_head_bytes())
        } else {
            None
        };

        let mut tab_state = FileTabState::from_request(&req, kind);
        if agyer_core::fs_guard::is_protected_agy_internal_path(&path, self.home_dir.as_deref()) {
            tab_state.display_name = format!("{} (只读)", tab_state.display_name);
        }
        tab_state.last_modified_unix_secs = meta.modified_unix_secs;
        tab_state.truncated_preview = preview_only;
        tab_state.total_size_bytes = meta.size_bytes;
        let descriptor = TabContainerView::make_file_descriptor(&req, tab_state);
        let tab_id = descriptor.id;

        let make_reload_cb = |load_full: bool| -> ViewerActionCallback {
            let weak = weak_self.clone();
            Arc::new(move |window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.reload_open_file_tab(tab_id, load_full, window, cx);
                });
            })
        };
        let make_save_cb = || -> ViewerSaveCallback {
            let weak = weak_self.clone();
            Arc::new(move |content, window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.save_open_file_tab(tab_id, content, window, cx);
                });
            })
        };

        let font_family = self.config.terminal.font_family.clone();
        let font_size = self.config.terminal.font_size;
        let line_height = self.config.terminal.line_height;
        let home_dir = self.home_dir.clone();

        let (viewer_handle, any_view): (FileViewerEntity, AnyView) = match kind {
            FileKind::Image => {
                let img_view = cx.new(|cx| {
                    let mut v = ImageViewerView::new(path.clone(), palette, cx);
                    v.set_loading(cx);
                    v.set_on_reload(make_reload_cb(false));
                    v
                });
                (FileViewerEntity::Image(img_view.clone()), img_view.into())
            }
            FileKind::Binary => {
                let meta_clone = meta.clone();
                let code_view = cx.new(|cx| {
                    let mut v = CodeViewerView::new(path.clone(), palette, cx);
                    v.set_font_config(font_family, font_size, line_height, cx);
                    v.set_binary_meta(meta_clone, cx);
                    v.set_on_reload(make_reload_cb(false));
                    v
                });
                (FileViewerEntity::Code(code_view.clone()), code_view.into())
            }
            FileKind::Markdown => {
                let backend_opt = Some(self.backend.clone());
                let open_file_cb = Self::make_open_file_cb(&weak_self);
                let open_url_cb = Self::make_open_url_cb(&weak_self);
                let md_view = cx.new(|cx| {
                    let mut v = MarkdownViewerView::new(path.clone(), palette, backend_opt, cx);
                    v.set_font_config(font_family, font_size, line_height, cx);
                    v.set_home_dir(home_dir);
                    v.set_loading(cx);
                    if req.line_start.is_some() {
                        v.jump_to_line(req.line_start, req.line_end, cx);
                    }
                    v.set_on_open_file(open_file_cb);
                    v.set_on_open_url(open_url_cb);
                    v.set_on_reload(make_reload_cb(false));
                    v.set_on_load_full(make_reload_cb(true));
                    v.set_on_save(make_save_cb());
                    v
                });
                (FileViewerEntity::Markdown(md_view.clone()), md_view.into())
            }
            FileKind::Text if crate::markdown_viewer::is_html_path(&path) => {
                let backend_opt = Some(self.backend.clone());
                let open_file_cb = Self::make_open_file_cb(&weak_self);
                let open_url_cb = Self::make_open_url_cb(&weak_self);
                let md_view = cx.new(|cx| {
                    let mut v = MarkdownViewerView::new(path.clone(), palette, backend_opt, cx);
                    v.set_font_config(font_family, font_size, line_height, cx);
                    v.set_home_dir(home_dir);
                    v.set_loading(cx);
                    if req.line_start.is_some() {
                        v.jump_to_line(req.line_start, req.line_end, cx);
                    }
                    v.set_on_open_file(open_file_cb);
                    v.set_on_open_url(open_url_cb);
                    v.set_on_reload(make_reload_cb(false));
                    v.set_on_load_full(make_reload_cb(true));
                    v.set_on_save(make_save_cb());
                    v
                });
                (FileViewerEntity::Markdown(md_view.clone()), md_view.into())
            }
            FileKind::Text | FileKind::Directory => {
                let code_view = cx.new(|cx| {
                    let mut v = CodeViewerView::new(path.clone(), palette, cx);
                    v.set_font_config(font_family, font_size, line_height, cx);
                    v.set_home_dir(home_dir);
                    v.jump_to_line(req.line_start, req.line_end, cx);
                    v.set_on_reload(make_reload_cb(false));
                    v.set_on_load_full(make_reload_cb(true));
                    v.set_on_save(make_save_cb());
                    v
                });
                (FileViewerEntity::Code(code_view.clone()), code_view.into())
            }
        };

        self.tab_container
            .update(cx, |tc, cx| tc.push_tab(descriptor, any_view, cx));
        self.files_sidebar
            .update(cx, |f, cx| f.set_selected_file(Some(path.clone()), cx));

        self.open_files.insert(
            tab_id,
            OpenFileEntry {
                path: path.clone(),
                kind,
                viewer: viewer_handle,
                last_modified_unix_secs: meta.modified_unix_secs,
                last_size_bytes: meta.size_bytes,
                loaded_full: !preview_only,
            },
        );

        self.rebuild_local_fs_watcher(window, cx);

        if kind != FileKind::Binary {
            self.load_file_tab_bytes(
                tab_id,
                max_bytes,
                req.line_start,
                req.line_end,
                false,
                window,
                cx,
            );
        }
    }

    fn reload_open_file_tab(
        &mut self,
        tab_id: TabId,
        force_full: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.open_files.get_mut(&tab_id) else {
            return;
        };
        let path = entry.path.clone();
        if force_full {
            entry.loaded_full = true;
        }
        let max_bytes = if entry.kind == FileKind::Image || entry.loaded_full {
            None
        } else if should_preview_head_only(entry.last_size_bytes, self.config.max_inline_bytes()) {
            Some(self.config.preview_head_bytes())
        } else {
            None
        };
        self.file_cache.invalidate(&path);
        self.load_file_tab_bytes(tab_id, max_bytes, None, None, true, window, cx);
    }

    fn apply_loaded_file_to_entry(
        current: &mut OpenFileEntry,
        file: agyer_core::fs_guard::FileContent,
        line_start: Option<usize>,
        line_end: Option<usize>,
        cx: &mut App,
    ) {
        current.last_modified_unix_secs = file.meta.modified_unix_secs;
        current.last_size_bytes = file.total_size_bytes;
        if !file.truncated {
            current.loaded_full = true;
        }
        match &current.viewer {
            FileViewerEntity::Image(v) => {
                v.update(cx, |img, cx| img.set_image_bytes(file.bytes, cx));
            }
            FileViewerEntity::Markdown(v) => {
                v.update(cx, |md, cx| {
                    md.set_content(file, cx);
                    if line_start.is_some() {
                        md.jump_to_line(line_start, line_end, cx);
                    }
                });
            }
            FileViewerEntity::Code(v) => {
                v.update(cx, |code, cx| {
                    if file.meta.kind == FileKind::Binary {
                        code.set_binary_meta(file.meta, cx);
                    } else {
                        code.set_content(file, cx);
                        if line_start.is_some() {
                            code.jump_to_line(line_start, line_end, cx);
                        }
                    }
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn load_file_tab_bytes(
        &mut self,
        tab_id: TabId,
        max_bytes: Option<u64>,
        line_start: Option<usize>,
        line_end: Option<usize>,
        bypass_cache: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.open_files.get(&tab_id).cloned() else {
            return;
        };

        // Serve from bounded LRU FileContentCache when fresh and complete (GEMINI.md §9.4).
        if !bypass_cache {
            if let Some(cached) = self.file_cache.get(&entry.path) {
                let satisfies_size = match max_bytes {
                    None => !cached.truncated,
                    Some(_) => true,
                };
                let matches_stat = entry.last_modified_unix_secs.is_none()
                    || (cached.meta.modified_unix_secs == entry.last_modified_unix_secs
                        && cached.total_size_bytes == entry.last_size_bytes);
                if satisfies_size && matches_stat {
                    if let Some(current) = self.open_files.get_mut(&tab_id) {
                        Self::apply_loaded_file_to_entry(current, cached, line_start, line_end, cx);
                    }
                    return;
                }
            }
        }

        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);
        let path = entry.path.clone();

        cx.spawn_in(window, async move |this, cx| {
            let read_limit = if entry.kind == FileKind::Image {
                None
            } else {
                max_bytes
            };
            let path_for_read = path.clone();
            let res = tokio
                .spawn(async move { backend.read_file_bytes(&path_for_read, read_limit).await })
                .await;

            let _ = this.update_in(cx, |view, _window, cx| {
                if view.host_generation != generation {
                    return;
                }
                match res {
                    Ok(Ok(file)) => {
                        view.file_cache.insert(path.clone(), file.clone());
                        if let Some(current) = view.open_files.get_mut(&tab_id) {
                            Self::apply_loaded_file_to_entry(
                                current, file, line_start, line_end, cx,
                            );
                        }
                    }
                    Ok(Err(BackendError::SshDisconnected(msg))) => {
                        view.mark_ssh_disconnected(msg, cx);
                    }
                    Ok(Err(err)) => {
                        if let Some(current) = view.open_files.get(&tab_id) {
                            let msg = err.to_string();
                            match &current.viewer {
                                FileViewerEntity::Image(v) => {
                                    v.update(cx, |img, cx| img.set_error(msg, cx));
                                }
                                FileViewerEntity::Code(v) => {
                                    v.update(cx, |code, cx| code.set_error(msg, cx));
                                }
                                FileViewerEntity::Markdown(v) => {
                                    v.update(cx, |md, cx| md.set_error(msg, cx));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if let Some(current) = view.open_files.get(&tab_id) {
                            let msg = e.to_string();
                            match &current.viewer {
                                FileViewerEntity::Image(v) => {
                                    v.update(cx, |img, cx| img.set_error(msg, cx));
                                }
                                FileViewerEntity::Code(v) => {
                                    v.update(cx, |code, cx| code.set_error(msg, cx));
                                }
                                FileViewerEntity::Markdown(v) => {
                                    v.update(cx, |md, cx| md.set_error(msg, cx));
                                }
                            }
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// On SSH tab re-activation, compares remote `stat_file` mtime/size and silently reloads if changed.
    fn check_ssh_file_mtime(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        if !self.host_id.is_ssh() || !matches!(self.connection_status, ConnectionStatus::Connected) {
            return;
        }
        let Some(entry) = self.open_files.get(&tab_id).cloned() else {
            return;
        };
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);
        let path = entry.path.clone();

        cx.spawn_in(window, async move |this, cx| {
            let res = tokio
                .spawn(async move { backend.stat_file(&path).await })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if view.host_generation != generation {
                    return;
                }
                match res {
                    Ok(Ok(meta)) => {
                        let changed = view.open_files.get(&tab_id).is_some_and(|e| {
                            e.last_modified_unix_secs != meta.modified_unix_secs
                                || e.last_size_bytes != meta.size_bytes
                        });
                        if changed {
                            if let Some(e) = view.open_files.get_mut(&tab_id) {
                                e.last_modified_unix_secs = meta.modified_unix_secs;
                                e.last_size_bytes = meta.size_bytes;
                            }
                            let load_full = view
                                .open_files
                                .get(&tab_id)
                                .is_some_and(|e| e.loaded_full);
                            view.reload_open_file_tab(tab_id, load_full, window, cx);
                        }
                    }
                    Ok(Err(BackendError::SshDisconnected(msg))) => {
                        view.mark_ssh_disconnected(msg, cx);
                    }
                    _ => {}
                }
            });
        })
        .detach();
    }

    fn open_external_url(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        let trimmed = url.trim();
        if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
            return;
        }
        if let Err(err) = Command::new("/usr/bin/open").arg(trimmed).spawn() {
            self.show_toast(format!("打开链接失败: {err}"), true, window, cx);
        }
    }

    fn reveal_in_finder(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.host_id.is_ssh() {
            return;
        }
        if let Err(err) = Command::new("/usr/bin/open").arg(path).spawn() {
            self.show_toast(format!("在 Finder 中打开失败: {err}"), true, window, cx);
        }
    }

    // -------------------------------------------------------------------------
    // Manual Terminal Tabs, Tab Activation & Tab Closing (GEMINI.md §7.1)
    // -------------------------------------------------------------------------

    fn spawn_manual_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cwd = self.current_context_project_dir();
        let term_id = TerminalId::next();
        let tab_id = TabId::next();
        let weak_self = cx.entity().downgrade();
        let open_file_cb = Self::make_open_file_cb(&weak_self);
        let open_url_cb = Self::make_open_url_cb(&weak_self);

        let host_id = self.host_id.clone();
        let term_cfg = self.config.terminal.clone();
        let palette = self.palette;
        let cwd_hint = cwd.clone();
        let home_hint = self.home_dir.clone();
        let (cols, rows) = self.primary_terminal_dimensions(cx);

        let term_view = cx.new(|cx| {
            let mut tv = TerminalView::new(term_id, false, host_id, term_cfg, palette, cx);
            tv.set_cwd_hint(cwd_hint);
            tv.set_home_dir_hint(home_hint);
            tv.set_on_open_file(open_file_cb);
            tv.set_on_open_url(open_url_cb);
            tv
        });

        let shell_label = if self.host_id.is_ssh() {
            format!("ssh · {}", self.host_id.ssh_alias().unwrap_or("shell"))
        } else {
            std::env::var("SHELL")
                .ok()
                .and_then(|s| {
                    Path::new(&s)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "zsh".to_string())
        };

        let descriptor = TabDescriptor {
            id: tab_id,
            title: shell_label,
            kind: TabKind::ManualTerminal(term_id),
        };
        let any_view: AnyView = term_view.clone().into();
        self.tab_container
            .update(cx, |tc, cx| tc.push_tab(descriptor, any_view, cx));
        self.manual_terminals.insert(tab_id, term_view.clone());

        let focus = term_view.read(cx).focus_handle(cx);
        window.focus(&focus);

        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);

        cx.spawn_in(window, async move |this, cx| {
            let res = tokio
                .spawn(async move {
                    backend
                        .spawn_shell_pty(cwd.as_deref(), cols, rows)
                        .await
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if view.host_generation != generation {
                    return;
                }
                match res {
                    Ok(Ok(pty)) => {
                        if let Some(term) = view.manual_terminals.get(&tab_id) {
                            term.update(cx, |t, cx| t.attach_pty(pty, cx));
                        } else {
                            let _ = pty.control.kill();
                        }
                    }
                    Ok(Err(BackendError::SshDisconnected(msg))) => {
                        view.mark_ssh_disconnected(msg, cx);
                    }
                    Ok(Err(err)) => {
                        view.show_toast(format!("新建终端失败: {err}"), true, window, cx);
                    }
                    Err(e) => {
                        view.show_toast(format!("新建终端任务异常: {e}"), true, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn focus_primary_terminal(&self, window: &mut Window, cx: &mut App) {
        let focus = self
            .tab_container
            .read(cx)
            .primary_terminal()
            .read(cx)
            .focus_handle(cx);
        window.focus(&focus);
    }

    fn activate_tab_and_sync(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tab_container
            .update(cx, |tc, cx| tc.activate_tab_and_focus(tab_id, window, cx));
        self.after_tab_activated(tab_id, window, cx);
    }

    fn after_tab_activated(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let descriptors = self.tab_container.read(cx).descriptors();
        let Some(desc) = descriptors.into_iter().find(|d| d.id == tab_id) else {
            return;
        };
        match desc.kind {
            TabKind::PrimaryAgyTerminal | TabKind::ManualTerminal(_) => {
                self.tab_container
                    .update(cx, |tc, cx| tc.focus_active_terminal(window, cx));
            }
            TabKind::FileViewer(file_state) => {
                self.files_sidebar.update(cx, |f, cx| {
                    f.set_selected_file(Some(file_state.path.clone()), cx);
                });
                if self.host_id.is_ssh() {
                    self.check_ssh_file_mtime(tab_id, window, cx);
                }
            }
        }
    }

    fn close_tab_cleanly(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        // Idempotent close: TabContainerView may have already removed the slot when triggered
        // via its `×` button or context menu, so always clean up our tracking maps as well.
        let _ = self
            .tab_container
            .update(cx, |tc, cx| tc.close_tab(tab_id, cx));

        if let Some(term) = self.manual_terminals.remove(&tab_id) {
            term.update(cx, |t, _| t.kill_pty());
        }
        if self.open_files.remove(&tab_id).is_some() {
            self.rebuild_local_fs_watcher(window, cx);
        }
        let next_active = self.tab_container.read(cx).active_tab_id();
        self.after_tab_activated(next_active, window, cx);
    }

    fn close_other_file_tabs(
        &mut self,
        keep_tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tab_container
            .update(cx, |tc, cx| tc.close_other_file_tabs(keep_tab_id, cx));
        self.open_files.retain(|id, _| *id == keep_tab_id);
        self.rebuild_local_fs_watcher(window, cx);
        let active = self.tab_container.read(cx).active_tab_id();
        self.after_tab_activated(active, window, cx);
    }

    fn close_all_file_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_container
            .update(cx, |tc, cx| tc.remove_file_tabs(cx));
        self.open_files.clear();
        self.rebuild_local_fs_watcher(window, cx);
        let active = self.tab_container.read(cx).active_tab_id();
        self.after_tab_activated(active, window, cx);
    }

    // -------------------------------------------------------------------------
    // Bind Directory / Compact / Clean / Context Menu / Host Switcher Handlers
    // -------------------------------------------------------------------------

    fn handle_files_bind_dir_request(
        &mut self,
        dropped_dir: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session_id) = self
            .browsing_session_id
            .clone()
            .filter(|id| id != PENDING_SESSION_UI_ID)
        else {
            self.show_toast("请先选择一个会话再绑定工程目录", false, window, cx);
            return;
        };

        if let Some(dir) = dropped_dir {
            self.bind_session_project_dir(session_id, dir, Vec::new(), window, cx);
            return;
        }

        if !self.host_id.is_ssh() {
            // Native macOS folder picker for Local host
            let rx = cx.prompt_for_paths(PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: Some(SharedString::from("选择会话关联的工程目录")),
            });
            cx.spawn_in(window, async move |this, cx| {
                if let Ok(Ok(Some(paths))) = rx.await {
                    if let Some(first) = paths.into_iter().next() {
                        let dir = first.to_string_lossy().into_owned();
                        let _ = this.update_in(cx, |view, window, cx| {
                            view.bind_session_project_dir(session_id, dir, Vec::new(), window, cx);
                        });
                    }
                }
            })
            .detach();
        } else {
            let title = self.session_title_for(&session_id);
            self.open_bind_project_modal(session_id, title, false, false, window, cx);
        }
    }

    fn open_bind_project_modal(
        &mut self,
        session_id: String,
        session_title: String,
        attach_after: bool,
        interrupt_before_attach: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.session_context_menu = None;
        self.host_switcher_popover = None;
        let current_dir = self
            .state
            .get_session(&self.host_id, &session_id)
            .and_then(|m| m.project_dir.clone());
        let recent_dirs = self.state.recent_dirs_for(&self.host_id).to_vec();
        let placeholder = if self.host_id.is_ssh() {
            "输入远端目录路径，例如 /home/ubuntu/project"
        } else {
            "选择或输入本机工程目录路径"
        };
        let input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder(placeholder);
            if let Some(dir) = current_dir {
                s.default_value(dir)
            } else {
                s
            }
        });
        input.update(cx, |s, cx| s.focus(window, cx));

        let sub = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.confirm_bind_project_modal(false, window, cx);
            }
        });

        self.modal = Some(WorkspaceModal::BindProjectDir(BindProjectModalData {
            session_id,
            session_title,
            attach_after,
            interrupt_before_attach,
            input,
            recent_dirs,
            _sub: sub,
        }));
        cx.notify();
    }

    fn confirm_bind_project_modal(
        &mut self,
        skip_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(WorkspaceModal::BindProjectDir(data)) = self.modal.take() else {
            return;
        };
        let dir = data.input.read(cx).value().trim().to_string();
        if !skip_dir && dir.is_empty() {
            // Re-open modal if required when not skipping
            self.modal = Some(WorkspaceModal::BindProjectDir(data));
            self.show_toast("请输入工程目录路径", true, window, cx);
            return;
        }

        let existing_extras = self
            .state
            .get_session(&self.host_id, &data.session_id)
            .map(|m| m.extra_dirs.clone())
            .unwrap_or_default();

        let chosen_dir = if skip_dir {
            None
        } else {
            self.bind_session_project_dir(
                data.session_id.clone(),
                dir.clone(),
                existing_extras.clone(),
                window,
                cx,
            );
            Some(dir)
        };

        if data.attach_after {
            self.execute_resume_in_primary(
                data.session_id,
                chosen_dir,
                existing_extras,
                data.interrupt_before_attach,
                window,
                cx,
            );
        }
        cx.notify();
    }

    fn bind_session_project_dir(
        &mut self,
        conversation_id: String,
        project_dir: String,
        extra_dirs: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing_extras = if extra_dirs.is_empty() {
            self.state
                .get_session(&self.host_id, &conversation_id)
                .map(|m| m.extra_dirs.clone())
                .unwrap_or_default()
        } else {
            extra_dirs
        };

        self.state.set_session_project(
            &self.host_id,
            &conversation_id,
            project_dir.clone(),
            existing_extras,
        );
        self.schedule_state_save(window, cx);
        self.rebuild_session_items(cx);
        if self.browsing_session_id.as_deref() == Some(conversation_id.as_str()) {
            self.sync_files_sidebar_context(window, cx);
            self.rebuild_local_fs_watcher(window, cx);
        }
        self.show_toast(
            format!(
                "已绑定工程目录: {}",
                shorten_home_path(&project_dir, self.home_dir.as_deref())
            ),
            false,
            window,
            cx,
        );
    }

    fn compact_session(
        &mut self,
        conversation_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);
        self.show_toast("正在压缩会话...", false, window, cx);

        cx.spawn_in(window, async move |this, cx| {
            let res = tokio
                .spawn(async move { backend.compact_conversation(&conversation_id).await })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if view.host_generation != generation {
                    return;
                }
                match res {
                    Ok(Ok(())) => {
                        view.show_toast("会话压缩完成", false, window, cx);
                        view.fetch_home_and_sessions(window, cx);
                    }
                    Ok(Err(BackendError::SshDisconnected(msg))) => {
                        view.mark_ssh_disconnected(msg, cx);
                    }
                    Ok(Err(err)) => {
                        view.show_toast(format!("压缩会话失败: {err}"), true, window, cx);
                    }
                    Err(e) => {
                        view.show_toast(format!("压缩会话任务异常: {e}"), true, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn clean_session(
        &mut self,
        conversation_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);
        let id_clone = conversation_id.clone();
        self.show_toast("正在清理会话...", false, window, cx);

        cx.spawn_in(window, async move |this, cx| {
            let res = tokio
                .spawn(async move { backend.clean_conversation(&conversation_id).await })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if view.host_generation != generation {
                    return;
                }
                match res {
                    Ok(Ok(())) => {
                        view.state.remove_session(&view.host_id, &id_clone);
                        if view.browsing_session_id.as_deref() == Some(id_clone.as_str()) {
                            view.browsing_session_id = None;
                        }
                        if view.attached_session_id.as_deref() == Some(id_clone.as_str()) {
                            view.attached_session_id = None;
                        }
                        view.schedule_state_save(window, cx);
                        view.show_toast("会话已删除", false, window, cx);
                        view.fetch_home_and_sessions(window, cx);
                    }
                    Ok(Err(BackendError::SshDisconnected(msg))) => {
                        view.mark_ssh_disconnected(msg, cx);
                    }
                    Ok(Err(err)) => {
                        view.show_toast(format!("删除会话失败: {err}"), true, window, cx);
                    }
                    Err(e) => {
                        view.show_toast(format!("删除会话任务异常: {e}"), true, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn handle_sessions_ui_request(
        &mut self,
        req: SessionsUiRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match req {
            SessionsUiRequest::ToggleHostSwitcher => {
                self.session_context_menu = None;
                self.app_menu_open = false;
                if self.host_switcher_popover.is_some() {
                    self.host_switcher_popover = None;
                    cx.notify();
                    return;
                }
                let ssh_hosts = load_ssh_hosts();
                self.sessions_sidebar
                    .update(cx, |s, cx| s.set_ssh_hosts(ssh_hosts.clone(), cx));
                let recent_ssh = self.state.recent_ssh_targets.clone();
                let current_host = self.host_id.clone();
                let palette = self.palette;
                let weak_self = cx.entity().downgrade();

                let on_select = {
                    let weak = weak_self.clone();
                    Arc::new(
                        move |target: HostId, new_window: bool, window: &mut Window, cx: &mut App| {
                            let _ = weak.update(cx, |this, cx| {
                                this.host_switcher_popover = None;
                                if let HostId::Ssh(alias) = &target {
                                    this.state.record_recent_ssh_target(alias.clone());
                                    this.schedule_state_save(window, cx);
                                }
                                if new_window {
                                    this.open_new_window(target, None, cx);
                                    cx.notify();
                                } else {
                                    this.request_switch_host(target, window, cx);
                                }
                            });
                        },
                    )
                };
                let on_close = {
                    let weak = weak_self;
                    Arc::new(move |_window: &mut Window, cx: &mut App| {
                        let _ = weak.update(cx, |this, cx| {
                            this.host_switcher_popover = None;
                            cx.notify();
                        });
                    })
                };

                let pop = cx.new(|cx| {
                    HostSwitcherPopoverView::new(
                        current_host,
                        ssh_hosts,
                        recent_ssh,
                        palette,
                        on_select,
                        on_close,
                        window,
                        cx,
                    )
                });
                self.host_switcher_popover = Some(pop);
                cx.notify();
            }
            SessionsUiRequest::ToggleAppMenu => {
                self.host_switcher_popover = None;
                self.session_context_menu = None;
                self.app_menu_open = !self.app_menu_open;
                if self.app_menu_open {
                    self.user_scripts = discover_scripts();
                }
                cx.notify();
            }
            SessionsUiRequest::OpenNewSessionModal => {
                self.open_new_session_modal(window, cx);
            }
            SessionsUiRequest::OpenSessionContextMenu { session, position } => {
                self.host_switcher_popover = None;
                self.app_menu_open = false;
                self.session_context_menu = Some(SessionContextMenuState { session, position });
                cx.notify();
            }
        }
    }

    fn handle_workspace_event(
        &mut self,
        event: WorkspaceEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            WorkspaceEvent::SwitchHost(target) => {
                self.request_switch_host(target, window, cx);
            }
            WorkspaceEvent::OpenHostInNewWindow(target) => {
                self.open_new_window(target, None, cx);
            }
            WorkspaceEvent::SelectBrowsingSession(id) => {
                self.select_browsing_session(id, window, cx);
            }
            WorkspaceEvent::AttachSessionToPrimaryTerminal(id) => {
                self.request_attach_session(id, window, cx);
            }
            WorkspaceEvent::OpenSessionInNewWindow(id) => {
                self.open_new_window(self.host_id.clone(), Some(id), cx);
            }
            WorkspaceEvent::StartNewSession(opts) => {
                self.request_start_new_session(opts, window, cx);
            }
            WorkspaceEvent::BindSessionProjectDir {
                conversation_id,
                project_dir,
                extra_dirs,
            } => {
                self.bind_session_project_dir(conversation_id, project_dir, extra_dirs, window, cx);
            }
            WorkspaceEvent::TogglePinSession(id) => {
                self.state.toggle_pin(&self.host_id, &id);
                self.schedule_state_save(window, cx);
                self.rebuild_session_items(cx);
            }
            WorkspaceEvent::CompactSession(id) => {
                self.compact_session(id, window, cx);
            }
            WorkspaceEvent::CleanSession(id) => {
                self.clean_session(id, window, cx);
            }
            WorkspaceEvent::RefreshSessions => {
                let ssh_hosts = load_ssh_hosts();
                self.sessions_sidebar
                    .update(cx, |s, cx| s.set_ssh_hosts(ssh_hosts, cx));
                self.fetch_home_and_sessions(window, cx);
            }
            WorkspaceEvent::RefreshFiles => {
                self.refresh_all_visible_dirs(window, cx);
            }
            WorkspaceEvent::AttachCurrentBrowsingSession => {
                if let Some(id) = self.browsing_session_id.clone() {
                    self.request_attach_session(id, window, cx);
                }
            }
            WorkspaceEvent::OpenFile(req) => {
                self.open_file(req, window, cx);
            }
            WorkspaceEvent::OpenExternalUrl(url) => {
                self.open_external_url(&url, window, cx);
            }
            WorkspaceEvent::ActivateTab(tab_id) => {
                self.activate_tab_and_sync(tab_id, window, cx);
            }
            WorkspaceEvent::CloseTab(tab_id) => {
                self.close_tab_cleanly(tab_id, window, cx);
            }
            WorkspaceEvent::CloseOtherFileTabs(keep_id) => {
                self.close_other_file_tabs(keep_id, window, cx);
            }
            WorkspaceEvent::CloseAllFileTabs => {
                self.close_all_file_tabs(window, cx);
            }
            WorkspaceEvent::NewManualTerminal => {
                self.spawn_manual_terminal(window, cx);
            }
            WorkspaceEvent::ReconnectSsh => {
                if self.host_id.is_ssh() {
                    self.start_ssh_interactive_handshake(window, cx);
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Column Resize & Global Keyboard Shortcuts (GEMINI.md §9.3)
    // -------------------------------------------------------------------------

    fn begin_resize(
        &mut self,
        target: ResizeDragTarget,
        event: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        let start_x: f32 = event.position.x.into();
        let start_width = match target {
            ResizeDragTarget::Col1 => self.col1_width,
            ResizeDragTarget::Col2 => self.col2_width,
        };
        self.active_drag = Some(ActiveResizeDrag {
            target,
            start_x,
            start_width,
        });
        cx.notify();
    }

    fn handle_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = self.active_drag else {
            return;
        };
        if !event.dragging() {
            self.active_drag = None;
            return;
        }
        let current_x: f32 = event.position.x.into();
        let delta = current_x - drag.start_x;
        match drag.target {
            ResizeDragTarget::Col1 => {
                self.col1_width = clamp_col1_width(drag.start_width + delta);
                self.state.window.col1_width = self.col1_width;
            }
            ResizeDragTarget::Col2 => {
                self.col2_width = clamp_col2_width(drag.start_width + delta);
                self.state.window.col2_width = self.col2_width;
            }
        }
        cx.notify();
    }

    fn handle_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_drag.take().is_some() {
            self.schedule_state_save(window, cx);
            cx.notify();
        }
    }

    fn on_toggle_col1(
        &mut self,
        _: &ToggleSessionsSidebar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_col1(cx);
        self.schedule_state_save(window, cx);
    }

    fn on_toggle_col2(
        &mut self,
        _: &ToggleFilesSidebar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_col2(cx);
        self.schedule_state_save(window, cx);
    }

    fn on_focus_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_container
            .update(cx, |tabs, cx| tabs.activate_index_and_focus(index, window, cx));
        let active_id = self.tab_container.read(cx).active_tab_id();
        self.after_tab_activated(active_id, window, cx);
    }

    fn on_close_active_tab(
        &mut self,
        _: &CloseActiveTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_id = self.tab_container.read(cx).active_tab_id();
        // Tab 1 is permanently protected inside `TabContainerView::close_tab`
        self.close_tab_cleanly(active_id, window, cx);
    }

    fn on_new_manual_terminal(
        &mut self,
        _: &NewManualTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.spawn_manual_terminal(window, cx);
    }

    fn on_focus_session_search(
        &mut self,
        _: &FocusSessionSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.col1_collapsed {
            self.col1_collapsed = false;
            self.state.window.col1_collapsed = false;
            self.schedule_state_save(window, cx);
        }
        self.sessions_sidebar
            .update(cx, |sidebar, cx| sidebar.focus_search_in(window, cx));
        cx.notify();
    }

    fn on_find_in_active_view(
        &mut self,
        _: &FindInActiveView,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tab_container
            .update(cx, |tc, cx| tc.find_in_active_tab(cx));
    }

    fn on_save_active_file(
        &mut self,
        _: &SaveActiveFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_id = self.tab_container.read(cx).active_tab_id();
        let Some(entry) = self.open_files.get(&active_id) else {
            return;
        };
        match &entry.viewer {
            FileViewerEntity::Markdown(v) => {
                let v = v.clone();
                v.update(cx, |view, cx| view.trigger_save(window, cx));
            }
            FileViewerEntity::Code(v) => {
                let v = v.clone();
                v.update(cx, |view, cx| view.trigger_save(window, cx));
            }
            FileViewerEntity::Image(_) => {}
        }
    }

    fn save_open_file_tab(
        &mut self,
        tab_id: TabId,
        content: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.open_files.get(&tab_id) else {
            return;
        };
        let path = entry.path.clone();
        let generation = self.host_generation;
        let backend = self.backend.clone();
        let tokio = self.tokio_handle(cx);
        let bytes = content.as_bytes().to_vec();

        cx.spawn_in(window, async move |this, cx| {
            let path_for_write = path.clone();
            let res = tokio
                .spawn(async move { backend.write_file_bytes(&path_for_write, &bytes).await })
                .await;

            let _ = this.update_in(cx, |view, window, cx| {
                if view.host_generation != generation {
                    return;
                }
                match res {
                    Ok(Ok(meta)) => {
                        view.file_cache.invalidate(&path);
                        if let Some(entry) = view.open_files.get_mut(&tab_id) {
                            entry.last_modified_unix_secs = meta.modified_unix_secs;
                            entry.last_size_bytes = meta.size_bytes;
                            let size = meta.size_bytes;
                            match &entry.viewer {
                                FileViewerEntity::Markdown(v) => {
                                    let v = v.clone();
                                    v.update(cx, |md, cx| md.mark_saved(content, size, cx));
                                }
                                FileViewerEntity::Code(v) => {
                                    let v = v.clone();
                                    v.update(cx, |code, cx| code.mark_saved(content, size, cx));
                                }
                                FileViewerEntity::Image(_) => {}
                            }
                        }
                        view.show_toast("已保存", false, window, cx);
                    }
                    Ok(Err(BackendError::SshDisconnected(msg))) => {
                        if let Some(entry) = view.open_files.get(&tab_id) {
                            match &entry.viewer {
                                FileViewerEntity::Markdown(v) => {
                                    let v = v.clone();
                                    v.update(cx, |md, cx| md.mark_save_failed(cx));
                                }
                                FileViewerEntity::Code(v) => {
                                    let v = v.clone();
                                    v.update(cx, |code, cx| code.mark_save_failed(cx));
                                }
                                FileViewerEntity::Image(_) => {}
                            }
                        }
                        view.mark_ssh_disconnected(msg, cx);
                    }
                    Ok(Err(err)) => {
                        if let Some(entry) = view.open_files.get(&tab_id) {
                            match &entry.viewer {
                                FileViewerEntity::Markdown(v) => {
                                    let v = v.clone();
                                    v.update(cx, |md, cx| md.mark_save_failed(cx));
                                }
                                FileViewerEntity::Code(v) => {
                                    let v = v.clone();
                                    v.update(cx, |code, cx| code.mark_save_failed(cx));
                                }
                                FileViewerEntity::Image(_) => {}
                            }
                        }
                        view.show_toast(format!("保存失败: {err}"), true, window, cx);
                    }
                    Err(e) => {
                        if let Some(entry) = view.open_files.get(&tab_id) {
                            match &entry.viewer {
                                FileViewerEntity::Markdown(v) => {
                                    let v = v.clone();
                                    v.update(cx, |md, cx| md.mark_save_failed(cx));
                                }
                                FileViewerEntity::Code(v) => {
                                    let v = v.clone();
                                    v.update(cx, |code, cx| code.mark_save_failed(cx));
                                }
                                FileViewerEntity::Image(_) => {}
                            }
                        }
                        view.show_toast(format!("保存任务异常: {e}"), true, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn on_clear_terminal(
        &mut self,
        _: &ClearTerminal,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tab_container
            .update(cx, |tc, cx| tc.clear_active_terminal(cx));
    }

    fn on_open_preferences(
        &mut self,
        _: &OpenPreferences,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_preferences_modal(cx);
    }

    fn on_clipboard_single_line_join(
        &mut self,
        _: &ClipboardSingleLineJoin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.transform_clipboard_single_line(true, window, cx);
    }

    fn on_clipboard_single_line_space(
        &mut self,
        _: &ClipboardSingleLineSpace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.transform_clipboard_single_line(false, window, cx);
    }

    fn on_open_scripts_dir(
        &mut self,
        _: &OpenScriptsDir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_scripts_directory(window, cx);
    }

    fn transform_clipboard_single_line(
        &mut self,
        join_directly: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.app_menu_open = false;
        let Some(raw) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            self.show_toast("剪贴板为空，无需转换", false, window, cx);
            return;
        };
        let transformed = if join_directly {
            clipboard_to_single_line_join(&raw)
        } else {
            clipboard_to_single_line_space(&raw)
        };
        if transformed.is_empty() {
            self.show_toast("剪贴板仅包含空白字符，无需转换", false, window, cx);
            return;
        }
        let char_count = transformed.chars().count();
        cx.write_to_clipboard(ClipboardItem::new_string(transformed));
        let mode_label = if join_directly { "直连" } else { "空格合并" };
        self.show_toast(
            format!("剪贴板已转为单行（{mode_label}，{char_count} 字符）"),
            false,
            window,
            cx,
        );
    }

    fn open_scripts_directory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.app_menu_open = false;
        match ensure_scripts_dir() {
            Ok(dir) => {
                if let Err(err) = Command::new("/usr/bin/open").arg(&dir).spawn() {
                    self.show_toast(
                        format!("无法打开脚本目录 {}: {err}", dir.display()),
                        true,
                        window,
                        cx,
                    );
                } else {
                    self.show_toast(
                        format!("已打开脚本目录 {}", dir.display()),
                        false,
                        window,
                        cx,
                    );
                }
            }
            Err(err) => {
                self.show_toast(format!("创建脚本目录失败: {err}"), true, window, cx);
            }
        }
    }

    fn run_user_script(
        &mut self,
        script: UserScript,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.app_menu_open = false;
        let stdin_text = match script.input {
            ScriptInput::Selection => self
                .tab_container
                .read(cx)
                .active_terminal()
                .and_then(|term| term.read(cx).selected_text())
                .or_else(|| cx.read_from_clipboard().and_then(|item| item.text()))
                .unwrap_or_default(),
            ScriptInput::Clipboard => cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default(),
        };

        let inherited_path = self.inherited_path.clone();
        let tokio_handle = self.tokio_handle(cx);
        let script_clone = script.clone();

        cx.spawn_in(window, async move |weak, cx| {
            let result = tokio_handle
                .spawn(async move {
                    run_script(
                        &script_clone,
                        &stdin_text,
                        inherited_path.as_deref(),
                        DEFAULT_SCRIPT_TIMEOUT,
                    )
                    .await
                })
                .await;

            let _ = weak.update_in(cx, |this, window, cx| match result {
                Ok(Ok(stdout)) => match script.output {
                    ScriptOutput::Clipboard => {
                        let chars = stdout.chars().count();
                        cx.write_to_clipboard(ClipboardItem::new_string(stdout));
                        this.show_toast(
                            format!("已执行「{}」（{chars} 字符已写入剪贴板）", script.name),
                            false,
                            window,
                            cx,
                        );
                    }
                    ScriptOutput::Paste => {
                        if let Some(term) = this.tab_container.read(cx).active_terminal() {
                            term.update(cx, |t, cx| t.paste_text(&stdout, cx));
                            this.show_toast(
                                format!("已执行「{}」并粘贴到终端", script.name),
                                false,
                                window,
                                cx,
                            );
                        } else {
                            cx.write_to_clipboard(ClipboardItem::new_string(stdout));
                            this.show_toast(
                                format!(
                                    "已执行「{}」（当前非终端标签页，结果已写入剪贴板）",
                                    script.name
                                ),
                                false,
                                window,
                                cx,
                            );
                        }
                    }
                    ScriptOutput::Toast => {
                        let preview = stdout.trim();
                        let msg = if preview.is_empty() {
                            format!("已执行「{}」", script.name)
                        } else {
                            let truncated: String = preview.chars().take(120).collect();
                            format!("「{}」: {truncated}", script.name)
                        };
                        this.show_toast(msg, false, window, cx);
                    }
                },
                Ok(Err(err)) => {
                    this.show_toast(err.to_string(), true, window, cx);
                }
                Err(join_err) => {
                    this.show_toast(
                        format!("脚本「{}」执行异常: {join_err}", script.name),
                        true,
                        window,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn open_preferences_modal(&mut self, cx: &mut Context<Self>) {
        self.app_menu_open = false;
        self.host_switcher_popover = None;
        self.session_context_menu = None;
        self.modal = Some(WorkspaceModal::Preferences);
        cx.notify();
    }

    fn apply_ui_font_size(&mut self, size: f32, window: &mut Window, cx: &mut Context<Self>) {
        self.config.ui.font_size = clamp_ui_font_size(size);
        self.refresh_theme(window, cx);
        self.persist_config_update(window, cx);
    }

    fn apply_terminal_font_size(
        &mut self,
        size: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let clamped = clamp_terminal_font_size(size);
        self.config.terminal.font_size = clamped;
        let family = self.config.terminal.font_family.clone();
        let line_height = self.config.terminal.line_height;
        self.tab_container.update(cx, |tabs, cx| {
            tabs.set_font_config(&family, clamped, line_height, cx);
        });
        self.refresh_theme(window, cx);
        self.persist_config_update(window, cx);
    }

    fn apply_theme_mode(&mut self, mode: ThemeMode, window: &mut Window, cx: &mut Context<Self>) {
        self.config.ui.theme = mode;
        self.refresh_theme(window, cx);
        self.persist_config_update(window, cx);
    }

    fn persist_config_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if cx.has_global::<AppGlobals>() {
            cx.global_mut::<AppGlobals>().config = self.config.clone();
        }
        let path = AppConfig::config_path();
        if let Err(err) = self.config.save_to(&path) {
            self.show_toast(format!("保存配置失败: {err}"), true, window, cx);
        }
    }

    // -------------------------------------------------------------------------
    // Rendering: Resize Handles, Banners, Popovers, Context Menu & Modals
    // -------------------------------------------------------------------------

    fn render_resize_handle(
        &self,
        id: &'static str,
        target: ResizeDragTarget,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dragging = self
            .active_drag
            .map(|d| d.target == target)
            .unwrap_or(false);
        let divider_color = if is_dragging {
            self.palette.resize_handle_hover
        } else {
            self.palette.border
        };

        div()
            .id(id)
            .w(px(5.0))
            .h_full()
            .flex_shrink_0()
            .cursor(CursorStyle::ResizeLeftRight)
            .flex()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                    this.begin_resize(target, event, cx);
                }),
            )
            .child(
                div()
                    .w(px(if is_dragging { 2.0 } else { 1.0 }))
                    .h_full()
                    .bg(divider_color),
            )
    }

    fn render_top_banners(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let palette = self.palette;

        if let Some(err_msg) = &self.ssh_disconnected_banner {
            let alert = palette.alert_colors(AlertTone::Caution);
            return Some(
                div()
                    .w_full()
                    .px(px(14.0))
                    .py(px(7.0))
                    .bg(alert.bg)
                    .border_b_1()
                    .border_color(alert.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .size(px(8.0))
                                    .rounded_full()
                                    .bg(palette.status_disconnected),
                            )
                            .child(
                                div()
                                    .text_size(gpui::rems(0.92))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(alert.fg)
                                    .child(format!(
                                        "SSH 连接已断开（已保留所有已打开文件标签页缓存）· {err_msg}"
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .id("ssh-banner-reconnect")
                            .px(px(10.0))
                            .py(px(3.5))
                            .rounded(px(5.0))
                            .bg(palette.accent)
                            .hover(move |s| s.opacity(0.92))
                            .cursor(CursorStyle::PointingHand)
                            .text_size(gpui::rems(0.84))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.on_accent_fg())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.start_ssh_interactive_handshake(window, cx);
                                }),
                            )
                            .child("重新连接"),
                    )
                    .into_any_element(),
            );
        }

        if let Some(session_id) = self.ssh_reconnected_resume_hint.clone() {
            let alert = palette.alert_colors(AlertTone::Tip);
            let title = self.session_title_for(&session_id);
            return Some(
                div()
                    .w_full()
                    .px(px(14.0))
                    .py(px(7.0))
                    .bg(alert.bg)
                    .border_b_1()
                    .border_color(alert.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(gpui::rems(0.92))
                            .text_color(alert.fg)
                            .child(format!("SSH 已重新连接，是否续接原会话「{title}」？")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id("ssh-resume-prev-session")
                                    .px(px(10.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(palette.status_connected)
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.84))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.on_accent_fg())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, window, cx| {
                                            this.ssh_reconnected_resume_hint = None;
                                            this.reconnect_resume_session_id = None;
                                            this.attach_session_to_primary(
                                                session_id.clone(),
                                                false,
                                                window,
                                                cx,
                                            );
                                        }),
                                    )
                                    .child("一键续接原会话"),
                            )
                            .child(
                                div()
                                    .id("ssh-resume-dismiss")
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(palette.surface_bg)
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.84))
                                    .text_color(palette.text_secondary)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.ssh_reconnected_resume_hint = None;
                                            this.reconnect_resume_session_id = None;
                                            cx.notify();
                                        }),
                                    )
                                    .child("忽略"),
                            ),
                    )
                    .into_any_element(),
            );
        }

        if let Some((msg, is_error)) = &self.toast_banner {
            let alert = palette.alert_colors(if *is_error {
                AlertTone::Caution
            } else {
                AlertTone::Note
            });
            return Some(
                div()
                    .w_full()
                    .px(px(14.0))
                    .py(px(6.0))
                    .bg(alert.bg)
                    .border_b_1()
                    .border_color(alert.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(gpui::rems(0.84))
                            .text_color(alert.fg)
                            .child(msg.clone()),
                    )
                    .child(
                        div()
                            .id("toast-dismiss")
                            .px(px(6.0))
                            .cursor(CursorStyle::PointingHand)
                            .text_size(gpui::rems(0.84))
                            .text_color(palette.text_secondary)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.toast_banner = None;
                                    cx.notify();
                                }),
                            )
                            .child("✕"),
                    )
                    .into_any_element(),
            );
        }

        None
    }

    fn render_context_menu(
        &self,
        menu: &SessionContextMenuState,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let session = menu.session.clone();
        let viewport = window.viewport_size();
        let vw: f32 = viewport.width.into();
        let vh: f32 = viewport.height.into();
        let mx: f32 = menu.position.x.into();
        let my: f32 = menu.position.y.into();
        let menu_w = 236.0_f32;
        let menu_h = 250.0_f32;
        let left = mx.min((vw - menu_w - 8.0).max(8.0)).max(8.0);
        let top = my.min((vh - menu_h - 8.0).max(8.0)).max(8.0);

        let id_attach = session.id.clone();
        let id_newwin = session.id.clone();
        let id_bind = session.id.clone();
        let title_bind = session.title.clone();
        let id_pin = session.id.clone();
        let id_compact = session.id.clone();
        let id_clean = session.id.clone();
        let title_clean = session.title.clone();
        let finder_dir = if !self.host_id.is_ssh() {
            session.project_dir.clone()
        } else {
            None
        };

        let pin_label = if session.pinned {
            "取消置顶"
        } else {
            "置顶会话"
        };

        let mut card = div()
            .id("session-context-menu-card")
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(menu_w))
            .rounded(px(8.0))
            .bg(palette.elevated_bg())
            .border_1()
            .border_color(palette.popover_border())
            .p(px(5.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(self.render_menu_item(
                "ctx-attach",
                "切入主终端",
                false,
                cx.listener(move |this, _, window, cx| {
                    this.session_context_menu = None;
                    this.request_attach_session(id_attach.clone(), window, cx);
                }),
            ))
            .child(self.render_menu_item(
                "ctx-newwin",
                "在新窗口打开",
                false,
                cx.listener(move |this, _, _, cx| {
                    this.session_context_menu = None;
                    this.open_new_window(this.host_id.clone(), Some(id_newwin.clone()), cx);
                    cx.notify();
                }),
            ))
            .child(div().my(px(2.0)).h(px(1.0)).bg(palette.border_subtle))
            .child(self.render_menu_item(
                "ctx-bind-dir",
                "指定 / 更改工程目录...",
                false,
                cx.listener(move |this, _, window, cx| {
                    this.session_context_menu = None;
                    this.open_bind_project_modal(
                        id_bind.clone(),
                        title_bind.clone(),
                        false,
                        false,
                        window,
                        cx,
                    );
                }),
            ))
            .child(self.render_menu_item(
                "ctx-pin",
                pin_label,
                false,
                cx.listener(move |this, _, window, cx| {
                    this.session_context_menu = None;
                    this.state.toggle_pin(&this.host_id, &id_pin);
                    this.schedule_state_save(window, cx);
                    this.rebuild_session_items(cx);
                    cx.notify();
                }),
            ));

        if let Some(dir) = finder_dir {
            card = card.child(self.render_menu_item(
                "ctx-finder",
                "在 Finder 中打开工程目录",
                false,
                cx.listener(move |this, _, window, cx| {
                    this.session_context_menu = None;
                    this.reveal_in_finder(&dir, window, cx);
                    cx.notify();
                }),
            ));
        }

        card = card
            .child(div().my(px(2.0)).h(px(1.0)).bg(palette.border_subtle))
            .child(self.render_menu_item(
                "ctx-compact",
                "压缩会话 (compact)",
                false,
                cx.listener(move |this, _, window, cx| {
                    this.session_context_menu = None;
                    this.compact_session(id_compact.clone(), window, cx);
                }),
            ))
            .child(self.render_menu_item(
                "ctx-clean",
                "删除会话 (clean)...",
                true,
                cx.listener(move |this, _, _, cx| {
                    this.session_context_menu = None;
                    this.modal = Some(WorkspaceModal::ConfirmCleanSession {
                        session_id: id_clean.clone(),
                        session_title: title_clean.clone(),
                    });
                    cx.notify();
                }),
            ));

        // Transparent backdrop to dismiss on outside click
        div()
            .id("session-context-menu-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.session_context_menu = None;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.session_context_menu = None;
                    cx.notify();
                }),
            )
            .child(card)
    }

    fn render_menu_item(
        &self,
        id: impl Into<gpui::ElementId>,
        label: impl Into<SharedString>,
        danger: bool,
        on_click: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        let palette = self.palette;
        let hover_bg = if danger {
            palette.danger_soft_bg()
        } else {
            palette.surface_hover_bg
        };
        let fg = if danger {
            palette.danger_fg
        } else {
            palette.text_primary
        };
        div()
            .id(id)
            .px(px(9.0))
            .py(px(5.5))
            .rounded(px(5.0))
            .hover(move |s| s.bg(hover_bg))
            .cursor(CursorStyle::PointingHand)
            .text_size(gpui::rems(0.92))
            .text_color(fg)
            .on_mouse_down(MouseButton::Left, on_click)
            .child(label.into())
    }

    fn render_modal_overlay(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let modal = self.modal.as_ref()?;
        let palette = self.palette;

        let card: gpui::AnyElement = match modal {
            WorkspaceModal::NewSession(dlg) => dlg.clone().into_any_element(),

            WorkspaceModal::Preferences => self.render_preferences_modal(cx),

            WorkspaceModal::HostSwitchGuard { target } => {
                let target_win = target.clone();
                let target_switch = target.clone();
                let label = target.display_label();
                self.render_dialog_frame(
                    "切换主机前确认",
                    format!(
                        "当前窗口存在活跃的终端会话或手动终端。切换到 [{label}] 将终止当前窗口的全部终端并清空旧主机文件标签页。"
                    ),
                    vec![
                        self.render_button(
                            "host-guard-cancel",
                            "取消",
                            ButtonKind::Secondary,
                            cx.listener(|this, _, _, cx| {
                                this.modal = None;
                                cx.notify();
                            }),
                        ),
                        self.render_button(
                            "host-guard-switch",
                            "关闭当前所有终端并切换",
                            ButtonKind::Danger,
                            cx.listener(move |this, _, window, cx| {
                                this.perform_switch_host_in_place(target_switch.clone(), window, cx);
                            }),
                        ),
                        self.render_button(
                            "host-guard-newwin",
                            format!("在新窗口打开 {label}（推荐）"),
                            ButtonKind::Primary,
                            cx.listener(move |this, _, _, cx| {
                                this.modal = None;
                                this.open_new_window(target_win.clone(), None, cx);
                                cx.notify();
                            }),
                        ),
                    ],
                )
            }

            WorkspaceModal::AttachSessionGuard {
                session_id,
                session_title,
            } => {
                let id_win = session_id.clone();
                let id_switch = session_id.clone();
                self.render_dialog_frame(
                    "主终端正在运行任务",
                    format!(
                        "Tab 1 主终端当前有前台进程正在运行。直接切入会话「{session_title}」将中断当前终端任务，建议在新窗口中并行打开。"
                    ),
                    vec![
                        self.render_button(
                            "attach-guard-cancel",
                            "取消",
                            ButtonKind::Secondary,
                            cx.listener(|this, _, _, cx| {
                                this.modal = None;
                                cx.notify();
                            }),
                        ),
                        self.render_button(
                            "attach-guard-interrupt",
                            "中断并切换",
                            ButtonKind::Danger,
                            cx.listener(move |this, _, window, cx| {
                                this.modal = None;
                                this.attach_session_to_primary(id_switch.clone(), true, window, cx);
                            }),
                        ),
                        self.render_button(
                            "attach-guard-newwin",
                            "在新窗口打开（推荐）",
                            ButtonKind::Primary,
                            cx.listener(move |this, _, _, cx| {
                                this.modal = None;
                                this.open_new_window(
                                    this.host_id.clone(),
                                    Some(id_win.clone()),
                                    cx,
                                );
                                cx.notify();
                            }),
                        ),
                    ],
                )
            }

            WorkspaceModal::StartNewSessionGuard { options } => {
                let opts_clone = options.clone();
                self.render_dialog_frame(
                    "主终端正在运行任务",
                    "Tab 1 主终端当前有前台进程正在运行。启动新会话将中断当前任务，是否继续？".to_string(),
                    vec![
                        self.render_button(
                            "new-sess-guard-cancel",
                            "取消",
                            ButtonKind::Secondary,
                            cx.listener(|this, _, _, cx| {
                                this.modal = None;
                                cx.notify();
                            }),
                        ),
                        self.render_button(
                            "new-sess-guard-confirm",
                            "中断当前任务并新建",
                            ButtonKind::Danger,
                            cx.listener(move |this, _, window, cx| {
                                this.execute_start_new_session(opts_clone.clone(), true, window, cx);
                            }),
                        ),
                    ],
                )
            }

            WorkspaceModal::BindProjectDir(data) => {
                let is_local = !self.host_id.is_ssh();
                let title = if data.attach_after {
                    format!("为「{}」选择工程目录", data.session_title)
                } else {
                    format!("指定工程目录 · {}", data.session_title)
                };
                let subtitle = if data.attach_after {
                    "该历史会话尚未关联工程目录，选定后将永久记录并在该目录中执行 agy -r。"
                } else {
                    "修改该会话关联的工程目录，第 2 栏工程目录树将立即同步更新。"
                };

                let mut recent_chips = div().flex().flex_wrap().gap(px(5.0));
                for (idx, dir) in data.recent_dirs.iter().take(6).enumerate() {
                    let dir_clone = dir.clone();
                    let short = shorten_home_path(dir, self.home_dir.as_deref());
                    recent_chips = recent_chips.child(
                        div()
                            .id(("bind-recent-chip", idx))
                            .px(px(8.0))
                            .py(px(3.5))
                            .rounded(px(4.0))
                            .bg(palette.surface_bg)
                            .hover(move |s| s.bg(palette.surface_hover_bg))
                            .border_1()
                            .border_color(palette.border_subtle)
                            .cursor(CursorStyle::PointingHand)
                            .text_size(gpui::rems(0.84))
                            .text_color(palette.text_secondary)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    if let Some(WorkspaceModal::BindProjectDir(d)) = &this.modal {
                                        d.input.update(cx, |inp, cx| {
                                            inp.set_value(dir_clone.clone(), window, cx);
                                        });
                                    }
                                    cx.notify();
                                }),
                            )
                            .child(short),
                    );
                }

                let mut footer_btns = vec![self.render_button(
                    "bind-modal-cancel",
                    "取消",
                    ButtonKind::Secondary,
                    cx.listener(|this, _, _, cx| {
                        this.modal = None;
                        cx.notify();
                    }),
                )];
                if data.attach_after {
                    footer_btns.push(self.render_button(
                        "bind-modal-skip",
                        "跳过，以当前目录启动",
                        ButtonKind::Secondary,
                        cx.listener(|this, _, window, cx| {
                            this.confirm_bind_project_modal(true, window, cx);
                        }),
                    ));
                }
                footer_btns.push(self.render_button(
                    "bind-modal-confirm",
                    if data.attach_after {
                        "绑定并切入终端"
                    } else {
                        "保存绑定"
                    },
                    ButtonKind::Primary,
                    cx.listener(|this, _, window, cx| {
                        this.confirm_bind_project_modal(false, window, cx);
                    }),
                ));

                let mut card_div = div()
                    .id("bind-project-modal-card")
                    .w(px(480.0))
                    .rounded(px(10.0))
                    .bg(palette.elevated_bg())
                    .border_1()
                    .border_color(palette.popover_border())
                    .p(px(18.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .text_size(gpui::rems(1.02))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text_primary)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(gpui::rems(0.92))
                            .text_color(palette.text_secondary)
                            .child(subtitle),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().flex_1().child(Input::new(&data.input).small().cleanable(true)))
                            .child(if is_local {
                                div()
                                    .id("bind-modal-pick-local")
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .rounded(px(6.0))
                                    .bg(palette.surface_bg)
                                    .hover(move |s| s.bg(palette.surface_hover_bg))
                                    .border_1()
                                    .border_color(palette.border)
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.92))
                                    .text_color(palette.text_primary)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _, window, cx| {
                                            let rx = cx.prompt_for_paths(PathPromptOptions {
                                                files: false,
                                                directories: true,
                                                multiple: false,
                                                prompt: Some(SharedString::from("选择工程目录")),
                                            });
                                            cx.spawn_in(window, async move |view, cx| {
                                                if let Ok(Ok(Some(paths))) = rx.await {
                                                    if let Some(first) = paths.into_iter().next() {
                                                        let s = first.to_string_lossy().into_owned();
                                                        let _ = view.update_in(cx, |this, window, cx| {
                                                            if let Some(WorkspaceModal::BindProjectDir(d)) = &this.modal {
                                                                d.input.update(cx, |inp, cx| {
                                                                    inp.set_value(s, window, cx);
                                                                });
                                                            }
                                                            cx.notify();
                                                        });
                                                    }
                                                }
                                            })
                                            .detach();
                                        }),
                                    )
                                    .child("浏览...")
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }),
                    );

                if !data.recent_dirs.is_empty() {
                    card_div = card_div.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .text_size(gpui::rems(0.84))
                                    .text_color(palette.text_muted)
                                    .child("最近常用目录"),
                            )
                            .child(recent_chips),
                    );
                }

                let mut footer = div().pt(px(6.0)).flex().items_center().justify_end().gap(px(8.0));
                for btn in footer_btns {
                    footer = footer.child(btn);
                }
                card_div.child(footer).into_any_element()
            }

            WorkspaceModal::ConfirmCleanSession {
                session_id,
                session_title,
            } => {
                let id_clean = session_id.clone();
                self.render_dialog_frame(
                    "确认删除会话？（危险操作）",
                    format!(
                        "即将执行 `agy conversations clean {session_id}` 永久删除会话「{session_title}」及其历史记录，此操作不可撤销。"
                    ),
                    vec![
                        self.render_button(
                            "clean-cancel",
                            "取消",
                            ButtonKind::Secondary,
                            cx.listener(|this, _, _, cx| {
                                this.modal = None;
                                cx.notify();
                            }),
                        ),
                        self.render_button(
                            "clean-confirm-delete",
                            "确认永久删除",
                            ButtonKind::Danger,
                            cx.listener(move |this, _, window, cx| {
                                this.modal = None;
                                this.clean_session(id_clean.clone(), window, cx);
                            }),
                        ),
                    ],
                )
            }
        };

        Some(
            div()
                .id("workspace-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(palette.modal_backdrop())
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.modal = None;
                        cx.notify();
                    }),
                )
                .child(card)
                .into_any_element(),
        )
    }

    fn render_dialog_frame(
        &self,
        title: impl Into<String>,
        description: String,
        actions: Vec<gpui::AnyElement>,
    ) -> gpui::AnyElement {
        let palette = self.palette;
        let mut footer = div()
            .pt(px(8.0))
            .flex()
            .items_center()
            .justify_end()
            .flex_wrap()
            .gap(px(8.0));
        for btn in actions {
            footer = footer.child(btn);
        }

        div()
            .id("workspace-confirm-dialog")
            .w(px(460.0))
            .rounded(px(10.0))
            .bg(palette.elevated_bg())
            .border_1()
            .border_color(palette.popover_border())
            .p(px(18.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(gpui::rems(1.02))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_primary)
                    .child(title.into()),
            )
            .child(
                div()
                    .text_size(gpui::rems(0.92))
                    .text_color(palette.text_secondary)
                    .child(description),
            )
            .child(footer)
            .into_any_element()
    }

    fn render_button(
        &self,
        id: &'static str,
        label: impl Into<String>,
        kind: ButtonKind,
        on_click: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> gpui::AnyElement {
        let palette = self.palette;
        let (bg, hover_bg, border, fg) = match kind {
            ButtonKind::Primary => (
                palette.accent,
                palette.accent,
                palette.accent,
                palette.on_accent_fg(),
            ),
            ButtonKind::Danger => (
                palette.danger_fg,
                palette.danger_fg,
                palette.danger_fg,
                palette.on_accent_fg(),
            ),
            ButtonKind::Secondary => (
                palette.surface_bg,
                palette.surface_hover_bg,
                palette.border,
                palette.text_primary,
            ),
        };

        div()
            .id(id)
            .px(px(12.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .bg(bg)
            .border_1()
            .border_color(border)
            .hover(move |s| {
                if matches!(kind, ButtonKind::Secondary) {
                    s.bg(hover_bg)
                } else {
                    s.opacity(0.9)
                }
            })
            .cursor(CursorStyle::PointingHand)
            .text_size(gpui::rems(0.92))
            .font_weight(if matches!(kind, ButtonKind::Secondary) {
                FontWeight::NORMAL
            } else {
                FontWeight::MEDIUM
            })
            .text_color(fg)
            .on_mouse_down(MouseButton::Left, on_click)
            .child(label.into())
            .into_any_element()
    }

    fn render_app_menu_popover(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let col2_label = if self.col2_collapsed {
            "展开文件栏 (⌘⇧E)"
        } else {
            "折叠文件栏 (⌘⇧E)"
        };
        let left_offset = (self.col1_width - 216.0).max(8.0);

        let mut popover = div()
            .id("app-menu-popover")
            .absolute()
            .left(px(left_offset))
            .top(px(44.0))
            .w(px(236.0))
            .rounded(px(8.0))
            .bg(palette.elevated_bg())
            .border_1()
            .border_color(palette.popover_border())
            .p(px(5.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(self.render_menu_item(
                "app-menu-preferences",
                "首选项... (⌘,)",
                false,
                cx.listener(|this, _, _, cx| {
                    this.open_preferences_modal(cx);
                }),
            ))
            .child(div().my(px(2.0)).h(px(1.0)).bg(palette.border_subtle))
            .child(self.render_menu_item(
                "app-menu-new-window",
                "新建窗口 (⌘N)",
                false,
                cx.listener(|this, _, _, cx| {
                    this.app_menu_open = false;
                    this.open_new_window(this.host_id.clone(), None, cx);
                    cx.notify();
                }),
            ))
            .child(self.render_menu_item(
                "app-menu-toggle-files",
                col2_label,
                false,
                cx.listener(|this, _, window, cx| {
                    this.app_menu_open = false;
                    this.toggle_col2(cx);
                    this.schedule_state_save(window, cx);
                }),
            ))
            .child(div().my(px(2.0)).h(px(1.0)).bg(palette.border_subtle))
            .child(self.render_menu_item(
                "app-menu-clip-single-join",
                "剪贴板转单行·直连 (⌘⇧J)",
                false,
                cx.listener(|this, _, window, cx| {
                    this.transform_clipboard_single_line(true, window, cx);
                }),
            ))
            .child(self.render_menu_item(
                "app-menu-clip-single-space",
                "剪贴板转单行·空格 (⌘⌥J)",
                false,
                cx.listener(|this, _, window, cx| {
                    this.transform_clipboard_single_line(false, window, cx);
                }),
            ));

        if !self.user_scripts.is_empty() {
            popover = popover.child(div().my(px(2.0)).h(px(1.0)).bg(palette.border_subtle));
            for (idx, script) in self.user_scripts.iter().enumerate() {
                let script_clone = script.clone();
                let label = script.name.clone();
                let id_str = format!("app-menu-script-{idx}");
                popover = popover.child(self.render_menu_item(
                    SharedString::from(id_str),
                    label,
                    false,
                    cx.listener(move |this, _, window, cx| {
                        this.run_user_script(script_clone.clone(), window, cx);
                    }),
                ));
            }
        }

        popover = popover
            .child(div().my(px(2.0)).h(px(1.0)).bg(palette.border_subtle))
            .child(self.render_menu_item(
                "app-menu-open-scripts-dir",
                "打开扩展脚本目录...",
                false,
                cx.listener(|this, _, window, cx| {
                    this.open_scripts_directory(window, cx);
                }),
            ));

        div()
            .id("app-menu-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.app_menu_open = false;
                    cx.notify();
                }),
            )
            .child(popover)
    }

    fn render_preferences_modal(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let palette = self.palette;
        let ui_size = clamp_ui_font_size(self.config.ui.font_size);
        let term_size = clamp_terminal_font_size(self.config.terminal.font_size);
        let current_theme = self.config.ui.theme;
        let presets: [f32; 5] = [13.0, 14.0, 16.0, 18.0, 20.0];

        // 1. UI Font Size controls
        let mut ui_presets = div().flex().items_center().gap(px(5.0)).flex_wrap();
        for (idx, preset) in presets.iter().enumerate() {
            let val = *preset;
            let active = (ui_size - val).abs() < 0.1;
            ui_presets = ui_presets.child(
                div()
                    .id(("pref-ui-preset", idx))
                    .px(px(9.0))
                    .py(px(3.5))
                    .rounded(px(5.0))
                    .bg(if active {
                        palette.accent_soft_bg
                    } else {
                        palette.surface_bg
                    })
                    .border_1()
                    .border_color(if active {
                        palette.accent
                    } else {
                        palette.border
                    })
                    .hover(move |s| {
                        s.bg(if active {
                            palette.accent_soft_bg
                        } else {
                            palette.surface_hover_bg
                        })
                    })
                    .cursor(CursorStyle::PointingHand)
                    .text_size(gpui::rems(0.84))
                    .text_color(if active {
                        palette.accent
                    } else {
                        palette.text_secondary
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.apply_ui_font_size(val, window, cx);
                        }),
                    )
                    .child(format!("{}", val as i32)),
            );
        }

        // 2. Terminal & Code Font Size controls
        let mut term_presets = div().flex().items_center().gap(px(5.0)).flex_wrap();
        for (idx, preset) in presets.iter().enumerate() {
            let val = *preset;
            let active = (term_size - val).abs() < 0.1;
            term_presets = term_presets.child(
                div()
                    .id(("pref-term-preset", idx))
                    .px(px(9.0))
                    .py(px(3.5))
                    .rounded(px(5.0))
                    .bg(if active {
                        palette.accent_soft_bg
                    } else {
                        palette.surface_bg
                    })
                    .border_1()
                    .border_color(if active {
                        palette.accent
                    } else {
                        palette.border
                    })
                    .hover(move |s| {
                        s.bg(if active {
                            palette.accent_soft_bg
                        } else {
                            palette.surface_hover_bg
                        })
                    })
                    .cursor(CursorStyle::PointingHand)
                    .text_size(gpui::rems(0.84))
                    .text_color(if active {
                        palette.accent
                    } else {
                        palette.text_secondary
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.apply_terminal_font_size(val, window, cx);
                        }),
                    )
                    .child(format!("{}", val as i32)),
            );
        }

        // 3. Appearance Theme segmented toggle
        let theme_options: [(ThemeMode, &str); 3] = [
            (ThemeMode::System, "跟随系统"),
            (ThemeMode::Dark, "深色"),
            (ThemeMode::Light, "浅色"),
        ];
        let mut theme_row = div().flex().items_center().gap(px(6.0));
        for (idx, (mode, label)) in theme_options.iter().enumerate() {
            let m = *mode;
            let active = current_theme == m;
            theme_row = theme_row.child(
                div()
                    .id(("pref-theme-mode", idx))
                    .flex_1()
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(if active {
                        palette.accent_soft_bg
                    } else {
                        palette.surface_bg
                    })
                    .border_1()
                    .border_color(if active {
                        palette.accent
                    } else {
                        palette.border
                    })
                    .hover(move |s| {
                        s.bg(if active {
                            palette.accent_soft_bg
                        } else {
                            palette.surface_hover_bg
                        })
                    })
                    .cursor(CursorStyle::PointingHand)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(gpui::rems(0.88))
                    .font_weight(if active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if active {
                        palette.accent
                    } else {
                        palette.text_primary
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.apply_theme_mode(m, window, cx);
                        }),
                    )
                    .child(*label),
            );
        }

        div()
            .id("preferences-modal-card")
            .w(px(500.0))
            .rounded(px(10.0))
            .bg(palette.elevated_bg())
            .border_1()
            .border_color(palette.popover_border())
            .p(px(18.0))
            .flex()
            .flex_col()
            .gap(px(14.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // Header
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(gpui::rems(1.08))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_primary)
                                    .child("首选项"),
                            )
                            .child(
                                div()
                                    .text_size(gpui::rems(0.80))
                                    .text_color(palette.text_muted)
                                    .child("更改将立即生效并自动保存至 config.toml"),
                            ),
                    )
                    .child(
                        div()
                            .id("pref-close-x")
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .hover(move |s| s.bg(palette.surface_hover_bg))
                            .cursor(CursorStyle::PointingHand)
                            .text_size(gpui::rems(0.95))
                            .text_color(palette.text_secondary)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.modal = None;
                                    cx.notify();
                                }),
                            )
                            .child("✕"),
                    ),
            )
            // Section 1: UI Font Size
            .child(
                div()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(palette.sidebar_bg)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .flex()
                    .flex_col()
                    .gap(px(9.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(gpui::rems(0.92))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.text_primary)
                                    .child("界面文字大小 (侧边栏 / 标签 / 菜单)"),
                            )
                            .child(
                                div()
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(palette.surface_bg)
                                    .text_size(gpui::rems(0.84))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.accent)
                                    .child(format!("{} px", ui_size as i32)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .id("pref-ui-dec")
                                            .w(px(28.0))
                                            .h(px(26.0))
                                            .rounded(px(5.0))
                                            .bg(palette.surface_bg)
                                            .hover(move |s| s.bg(palette.surface_hover_bg))
                                            .border_1()
                                            .border_color(palette.border)
                                            .cursor(CursorStyle::PointingHand)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(gpui::rems(0.95))
                                            .text_color(palette.text_primary)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, window, cx| {
                                                    this.apply_ui_font_size(ui_size - 1.0, window, cx);
                                                }),
                                            )
                                            .child("−"),
                                    )
                                    .child(
                                        div()
                                            .id("pref-ui-inc")
                                            .w(px(28.0))
                                            .h(px(26.0))
                                            .rounded(px(5.0))
                                            .bg(palette.surface_bg)
                                            .hover(move |s| s.bg(palette.surface_hover_bg))
                                            .border_1()
                                            .border_color(palette.border)
                                            .cursor(CursorStyle::PointingHand)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(gpui::rems(0.95))
                                            .text_color(palette.text_primary)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, window, cx| {
                                                    this.apply_ui_font_size(ui_size + 1.0, window, cx);
                                                }),
                                            )
                                            .child("+"),
                                    ),
                            )
                            .child(ui_presets)
                            .child(
                                div()
                                    .id("pref-ui-reset")
                                    .px(px(8.0))
                                    .py(px(3.5))
                                    .rounded(px(5.0))
                                    .bg(palette.surface_bg)
                                    .hover(move |s| s.bg(palette.surface_hover_bg))
                                    .border_1()
                                    .border_color(palette.border)
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.80))
                                    .text_color(palette.text_secondary)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.apply_ui_font_size(16.0, window, cx);
                                        }),
                                    )
                                    .child("恢复默认"),
                            ),
                    ),
            )
            // Section 2: Terminal & Code Font Size
            .child(
                div()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(palette.sidebar_bg)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .flex()
                    .flex_col()
                    .gap(px(9.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(gpui::rems(0.92))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.text_primary)
                                    .child("终端与代码文字大小"),
                            )
                            .child(
                                div()
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(palette.surface_bg)
                                    .text_size(gpui::rems(0.84))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.accent)
                                    .child(format!("{term_size:.1} pt")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .id("pref-term-dec")
                                            .w(px(28.0))
                                            .h(px(26.0))
                                            .rounded(px(5.0))
                                            .bg(palette.surface_bg)
                                            .hover(move |s| s.bg(palette.surface_hover_bg))
                                            .border_1()
                                            .border_color(palette.border)
                                            .cursor(CursorStyle::PointingHand)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(gpui::rems(0.95))
                                            .text_color(palette.text_primary)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, window, cx| {
                                                    this.apply_terminal_font_size(
                                                        term_size - 0.5,
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child("−"),
                                    )
                                    .child(
                                        div()
                                            .id("pref-term-inc")
                                            .w(px(28.0))
                                            .h(px(26.0))
                                            .rounded(px(5.0))
                                            .bg(palette.surface_bg)
                                            .hover(move |s| s.bg(palette.surface_hover_bg))
                                            .border_1()
                                            .border_color(palette.border)
                                            .cursor(CursorStyle::PointingHand)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(gpui::rems(0.95))
                                            .text_color(palette.text_primary)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, window, cx| {
                                                    this.apply_terminal_font_size(
                                                        term_size + 0.5,
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child("+"),
                                    ),
                            )
                            .child(term_presets)
                            .child(
                                div()
                                    .id("pref-term-reset")
                                    .px(px(8.0))
                                    .py(px(3.5))
                                    .rounded(px(5.0))
                                    .bg(palette.surface_bg)
                                    .hover(move |s| s.bg(palette.surface_hover_bg))
                                    .border_1()
                                    .border_color(palette.border)
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.80))
                                    .text_color(palette.text_secondary)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.apply_terminal_font_size(16.0, window, cx);
                                        }),
                                    )
                                    .child("恢复默认"),
                            ),
                    ),
            )
            // Section 3: Appearance Theme
            .child(
                div()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(palette.sidebar_bg)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(gpui::rems(0.92))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_primary)
                            .child("外观主题"),
                    )
                    .child(theme_row),
            )
            // Footer
            .child(
                div()
                    .pt(px(4.0))
                    .flex()
                    .items_center()
                    .justify_end()
                    .child(self.render_button(
                        "pref-close-btn",
                        "关闭",
                        ButtonKind::Primary,
                        cx.listener(|this, _, _, cx| {
                            this.modal = None;
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }
}

#[derive(Clone, Copy)]
enum ButtonKind {
    Primary,
    Secondary,
    Danger,
}

impl Focusable for WorkspaceView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut columns = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row();

        // Column 1: Host Switcher & Session List (160px..=360px, default 220px, Cmd+B toggle)
        if !self.col1_collapsed {
            columns = columns
                .child(
                    div()
                        .w(px(self.col1_width))
                        .h_full()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .child(self.sessions_sidebar.clone()),
                )
                .child(self.render_resize_handle("col1-resize-handle", ResizeDragTarget::Col1, cx));
        }

        // Column 2: Dual Directory Tree (180px..=480px, default 260px, Cmd+Shift+E toggle)
        if !self.col2_collapsed {
            columns = columns
                .child(
                    div()
                        .w(px(self.col2_width))
                        .h_full()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .child(self.files_sidebar.clone()),
                )
                .child(self.render_resize_handle("col2-resize-handle", ResizeDragTarget::Col2, cx));
        }

        // Column 3: Flexible Tab Container & Work Area
        columns = columns.child(
            div()
                .flex_1()
                .min_w(px(320.0))
                .h_full()
                .overflow_hidden()
                .child(self.tab_container.clone()),
        );

        let mut root = div()
            .id("agyer-workspace-root")
            .relative()
            .key_context("Workspace")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_toggle_col1))
            .on_action(cx.listener(Self::on_toggle_col2))
            .on_action(cx.listener(|this, _: &FocusTab1, w, cx| this.on_focus_tab(1, w, cx)))
            .on_action(cx.listener(|this, _: &FocusTab2, w, cx| this.on_focus_tab(2, w, cx)))
            .on_action(cx.listener(|this, _: &FocusTab3, w, cx| this.on_focus_tab(3, w, cx)))
            .on_action(cx.listener(|this, _: &FocusTab4, w, cx| this.on_focus_tab(4, w, cx)))
            .on_action(cx.listener(|this, _: &FocusTab5, w, cx| this.on_focus_tab(5, w, cx)))
            .on_action(cx.listener(|this, _: &FocusTab6, w, cx| this.on_focus_tab(6, w, cx)))
            .on_action(cx.listener(|this, _: &FocusTab7, w, cx| this.on_focus_tab(7, w, cx)))
            .on_action(cx.listener(|this, _: &FocusTab8, w, cx| this.on_focus_tab(8, w, cx)))
            .on_action(cx.listener(|this, _: &FocusTab9, w, cx| this.on_focus_tab(9, w, cx)))
            .on_action(cx.listener(Self::on_close_active_tab))
            .on_action(cx.listener(Self::on_new_manual_terminal))
            .on_action(cx.listener(Self::on_focus_session_search))
            .on_action(cx.listener(Self::on_find_in_active_view))
            .on_action(cx.listener(Self::on_save_active_file))
            .on_action(cx.listener(Self::on_clear_terminal))
            .on_action(cx.listener(Self::on_open_preferences))
            .on_action(cx.listener(Self::on_clipboard_single_line_join))
            .on_action(cx.listener(Self::on_clipboard_single_line_space))
            .on_action(cx.listener(Self::on_open_scripts_dir))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                if event.keystroke.key == "escape"
                    && (this.host_switcher_popover.is_some()
                        || this.app_menu_open
                        || this.session_context_menu.is_some()
                        || this.modal.is_some())
                {
                    this.host_switcher_popover = None;
                    this.app_menu_open = false;
                    this.session_context_menu = None;
                    this.modal = None;
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                this.handle_mouse_move(event, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    this.handle_mouse_up(event, window, cx);
                }),
            )
            .size_full()
            .flex()
            .flex_col()
            .bg(self.palette.window_bg)
            .text_color(self.palette.text_primary);

        // Optional lightweight status banners (SSH disconnect / reconnect / toast)
        if let Some(banner) = self.render_top_banners(cx) {
            root = root.child(banner);
        }

        // Main three-column body
        root = root.child(columns);

        // Overlay 1: Host Switcher Popover (rendered above Column 1 clip boundaries)
        if let Some(pop) = &self.host_switcher_popover {
            root = root.child(
                div()
                    .id("host-switcher-backdrop")
                    .absolute()
                    .inset_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.host_switcher_popover = None;
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(8.0))
                            .top(px(40.0))
                            .child(pop.clone()),
                    ),
            );
        }

        // Overlay 1b: In-app Menu Popover
        if self.app_menu_open {
            root = root.child(self.render_app_menu_popover(cx));
        }

        // Overlay 2: Right-click Session Context Menu
        if let Some(menu) = &self.session_context_menu {
            root = root.child(self.render_context_menu(menu, window, cx));
        }

        // Overlay 3: Centered Modal Dialogs (New Session / Guards / Bind Dir / Clean Confirm)
        if let Some(modal_el) = self.render_modal_overlay(cx) {
            root = root.child(modal_el);
        }

        root
    }
}

fn build_backend(
    host_id: &HostId,
    config: &AppConfig,
    inherited_path: Option<String>,
) -> Arc<dyn HostBackend> {
    match host_id {
        HostId::Local => Arc::new(LocalBackend::new(config.clone(), inherited_path)),
        HostId::Ssh(alias) => Arc::new(SshBackend::new(alias.clone(), config.clone())),
    }
}

fn format_agy_not_found_guidance(host_id: &HostId, host_label: &str, hint: &str) -> String {
    let config_path = AppConfig::config_path();
    let cfg_display = config_path.to_string_lossy();
    match host_id {
        HostId::Local => format!(
            "未在本机 PATH 中找到 `agy` ({hint})。\n请确认已安装 `agy`，或在 {cfg_display} 中配置：\n[local]\nagy_path = \"/Users/你的用户名/.local/bin/agy\""
        ),
        HostId::Ssh(alias) => format!(
            "远端主机 {host_label} 上未找到 `agy` ({hint})。\nagyer 不会擅自修改远端 Shell 配置；请检查远端 PATH，或在 {cfg_display} 中单独指定：\n[hosts.{alias}]\nagy_path = \"/path/to/remote/agy\""
        ),
    }
}

fn should_dispatch_initial_attach(
    has_target: bool,
    primary_pty_attached: bool,
    primary_pty_alive: bool,
    is_ssh: bool,
    is_connected: bool,
) -> bool {
    if !has_target || !primary_pty_attached || !primary_pty_alive {
        return false;
    }
    if is_ssh && !is_connected {
        return false;
    }
    true
}

pub fn clamp_ui_font_size(size: f32) -> f32 {
    if !size.is_finite() {
        return 16.0;
    }
    size.clamp(12.0, 24.0)
}

pub fn clamp_terminal_font_size(size: f32) -> f32 {
    if !size.is_finite() {
        return 16.0;
    }
    size.clamp(10.0, 24.0)
}

pub fn clamp_col1_width(width: f32) -> f32 {
    if !width.is_finite() {
        return COL1_DEFAULT_WIDTH;
    }
    width.clamp(COL1_MIN_WIDTH, COL1_MAX_WIDTH)
}

pub fn clamp_col2_width(width: f32) -> f32 {
    if !width.is_finite() {
        return COL2_DEFAULT_WIDTH;
    }
    width.clamp(COL2_MIN_WIDTH, COL2_MAX_WIDTH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_width_clamping_respects_spec_bounds() {
        assert_eq!(clamp_col1_width(100.0), COL1_MIN_WIDTH);
        assert_eq!(clamp_col1_width(220.0), 220.0);
        assert_eq!(clamp_col1_width(500.0), COL1_MAX_WIDTH);
        assert_eq!(clamp_col1_width(f32::NAN), COL1_DEFAULT_WIDTH);

        assert_eq!(clamp_col2_width(50.0), COL2_MIN_WIDTH);
        assert_eq!(clamp_col2_width(260.0), 260.0);
        assert_eq!(clamp_col2_width(900.0), COL2_MAX_WIDTH);
        assert_eq!(clamp_col2_width(f32::INFINITY), COL2_DEFAULT_WIDTH);
    }

    #[test]
    fn agy_not_found_guidance_mentions_config_sections() {
        let local_msg = format_agy_not_found_guidance(&HostId::Local, "Local", "not in PATH");
        assert!(local_msg.contains("[local]"));
        assert!(local_msg.contains("agy_path"));

        let ssh_msg = format_agy_not_found_guidance(
            &HostId::Ssh("prod-gpu".into()),
            "ssh:prod-gpu",
            "exit 127",
        );
        assert!(ssh_msg.contains("[hosts.prod-gpu]"));
        assert!(ssh_msg.contains("不会擅自修改远端"));
    }

    #[test]
    fn initial_attach_gate_requires_live_pty_and_ssh_connection() {
        // Must NOT dispatch before PTY is attached (prevents SSH/Local new-window race)
        assert!(!should_dispatch_initial_attach(true, false, false, false, true));
        assert!(!should_dispatch_initial_attach(true, false, false, true, true));
        // Must NOT dispatch if PTY already exited
        assert!(!should_dispatch_initial_attach(true, true, false, false, true));
        // SSH must wait until ControlMaster is connected even after handshake PTY attaches
        assert!(!should_dispatch_initial_attach(true, true, true, true, false));
        // Ready cases
        assert!(should_dispatch_initial_attach(true, true, true, false, true));
        assert!(should_dispatch_initial_attach(true, true, true, true, true));
        // No target -> false
        assert!(!should_dispatch_initial_attach(false, true, true, false, true));
    }

    #[test]
    fn preference_font_sizes_clamp_within_supported_bounds() {
        assert_eq!(clamp_ui_font_size(8.0), 12.0);
        assert_eq!(clamp_ui_font_size(16.0), 16.0);
        assert_eq!(clamp_ui_font_size(32.0), 24.0);
        assert_eq!(clamp_ui_font_size(f32::NAN), 16.0);

        assert_eq!(clamp_terminal_font_size(6.0), 10.0);
        assert_eq!(clamp_terminal_font_size(14.5), 14.5);
        assert_eq!(clamp_terminal_font_size(40.0), 24.0);
        assert_eq!(clamp_terminal_font_size(f32::INFINITY), 16.0);
    }
}
