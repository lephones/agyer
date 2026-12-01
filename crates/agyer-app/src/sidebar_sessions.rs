use std::sync::Arc;

use agyer_core::agy_cli::{AgyLaunchOptions, AgyMode, ConversationStatus};
use agyer_core::backend::{ConnectionStatus, HostId};
use agyer_core::ssh_config::SshHostEntry;
use gpui::{
    div, px, App, AppContext, Context, CursorStyle, Entity, FontWeight, InteractiveElement,
    IntoElement, MouseButton, MouseDownEvent, ParentElement, PathPromptOptions, Pixels, Point,
    Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::Sizable as _;

use crate::app_types::{SessionViewItem, WorkspaceEvent, WorkspaceEventCallback};
use crate::theme::{AlertTone, ThemePalette};

/// UI-level requests emitted from Column 1 to `WorkspaceView` for overlays & modals
/// that must render above the column clip boundaries.
#[derive(Debug, Clone)]
pub enum SessionsUiRequest {
    ToggleHostSwitcher,
    ToggleAppMenu,
    OpenNewSessionModal,
    OpenSessionContextMenu {
        session: SessionViewItem,
        position: Point<Pixels>,
    },
}

pub type SessionsUiCallback = Arc<dyn Fn(SessionsUiRequest, &mut Window, &mut App) + Send + Sync>;

/// Column 1: Host Switcher header, live search (`Cmd+Shift+F`), session list with strict
/// Click=Browse / Double-Click=Attach / Cmd+Click=New Window semantics, error guidance,
/// and right-click context menu trigger (GEMINI.md §3.2, §3.3 & §5).
pub struct SessionsSidebarView {
    host_id: HostId,
    status: ConnectionStatus,
    ssh_hosts: Vec<SshHostEntry>,
    sessions: Vec<SessionViewItem>,
    filter_query: String,
    home_dir: Option<String>,
    is_loading: bool,
    error_banner: Option<String>,
    palette: ThemePalette,
    on_event: Option<WorkspaceEventCallback>,
    on_ui_request: Option<SessionsUiCallback>,
    search_input: Option<Entity<InputState>>,
    pending_focus_search: bool,
    scroll_handle: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl SessionsSidebarView {
    pub fn new(host_id: HostId, palette: ThemePalette, _cx: &mut Context<Self>) -> Self {
        Self {
            host_id,
            status: ConnectionStatus::Connected,
            ssh_hosts: Vec::new(),
            sessions: Vec::new(),
            filter_query: String::new(),
            home_dir: None,
            is_loading: false,
            error_banner: None,
            palette,
            on_event: None,
            on_ui_request: None,
            search_input: None,
            pending_focus_search: false,
            scroll_handle: ScrollHandle::new(),
            _subscriptions: Vec::new(),
        }
    }

    pub fn set_on_event(&mut self, cb: WorkspaceEventCallback) {
        self.on_event = Some(cb);
    }

    pub fn set_on_ui_request(&mut self, cb: SessionsUiCallback) {
        self.on_ui_request = Some(cb);
    }

    pub fn set_palette(&mut self, palette: ThemePalette, cx: &mut Context<Self>) {
        self.palette = palette;
        cx.notify();
    }

    pub fn set_host_status(
        &mut self,
        host_id: HostId,
        status: ConnectionStatus,
        cx: &mut Context<Self>,
    ) {
        self.host_id = host_id;
        self.status = status;
        cx.notify();
    }

    pub fn set_ssh_hosts(&mut self, hosts: Vec<SshHostEntry>, cx: &mut Context<Self>) {
        self.ssh_hosts = hosts;
        cx.notify();
    }

    #[allow(dead_code)]
    pub fn ssh_hosts(&self) -> &[SshHostEntry] {
        &self.ssh_hosts
    }

    pub fn set_home_dir(&mut self, home: Option<String>, cx: &mut Context<Self>) {
        self.home_dir = home;
        cx.notify();
    }

    pub fn set_loading(&mut self, loading: bool, cx: &mut Context<Self>) {
        self.is_loading = loading;
        cx.notify();
    }

    pub fn set_sessions(&mut self, sessions: Vec<SessionViewItem>, cx: &mut Context<Self>) {
        self.sessions = sessions;
        self.is_loading = false;
        cx.notify();
    }

    pub fn set_error(&mut self, message: Option<String>, cx: &mut Context<Self>) {
        self.error_banner = message;
        self.is_loading = false;
        cx.notify();
    }

    #[allow(dead_code)]
    pub fn focus_search(&mut self, cx: &mut Context<Self>) {
        self.pending_focus_search = true;
        cx.notify();
    }

    pub fn focus_search_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_search_input(window, cx);
        if let Some(input) = self.search_input.clone() {
            input.update(cx, |state, cx| state.focus(window, cx));
            self.pending_focus_search = false;
        }
        cx.notify();
    }

    fn ensure_search_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_input.is_some() {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("搜索会话... (⌘⇧F)"));
        let sub = cx.subscribe_in(&input, window, |this, state, event: &InputEvent, _win, cx| {
            if matches!(event, InputEvent::Change) {
                this.filter_query = state.read(cx).value().to_string();
                cx.notify();
            }
        });
        self._subscriptions.push(sub);
        self.search_input = Some(input);
    }

    fn emit_event(&self, event: WorkspaceEvent, window: &mut Window, cx: &mut App) {
        if let Some(cb) = &self.on_event {
            let cb = cb.clone();
            // Defer so the emitting sidebar's entity is returned to the app before the
            // workspace handler mutates it again (avoids gpui double-lease panic).
            window.defer(cx, move |window, cx| cb(event, window, cx));
        }
    }

    fn emit_ui_request(&self, req: SessionsUiRequest, window: &mut Window, cx: &mut App) {
        if let Some(cb) = &self.on_ui_request {
            let cb = cb.clone();
            // Same as above: the request handler (e.g. ToggleHostSwitcher) updates the
            // sidebar synchronously, which would re-borrow a still-leased entity.
            window.defer(cx, move |window, cx| cb(req, window, cx));
        }
    }

    fn render_session_row(
        &self,
        idx: usize,
        item: &SessionViewItem,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let is_browsing = item.is_browsing;
        let is_attached = item.is_attached;
        let is_pending = item.is_pending;

        let row_bg = if is_browsing {
            palette.surface_active_bg
        } else {
            gpui::transparent_black()
        };
        let row_hover_bg = if is_browsing {
            palette.surface_active_bg
        } else {
            palette.surface_hover_bg
        };

        let title_display = if item.title.trim().is_empty() {
            if is_pending {
                "新建会话".to_string()
            } else {
                short_session_id(&item.id)
            }
        } else {
            item.title.clone()
        };

        let dir_display = match item.project_dir.as_deref() {
            Some(dir) if !dir.trim().is_empty() => {
                shorten_home_path(dir, self.home_dir.as_deref())
            }
            _ => "(未绑定 · 双击指定目录)".to_string(),
        };
        let has_dir = item
            .project_dir
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty());

        let meta_line = if is_pending {
            "等待首轮对话生成会话 ID...".to_string()
        } else {
            let mut parts = Vec::new();
            if !item.size_display.is_empty() {
                parts.push(item.size_display.clone());
            }
            if !item.modified_display.is_empty() {
                parts.push(item.modified_display.clone());
            }
            parts.join(" · ")
        };

        let session_id_for_left = item.id.clone();
        let session_for_right = item.clone();

        let left_badge = if is_attached {
            // Permanent bright green terminal badge for the session attached to Tab 1 (GEMINI.md §5.3)
            div()
                .mt(px(2.0))
                .px(px(4.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(palette.connected_soft_bg())
                .border_1()
                .border_color(palette.status_connected)
                .text_size(gpui::rems(0.75))
                .font_weight(FontWeight::BOLD)
                .text_color(palette.status_connected)
                .flex_shrink_0()
                .child(">_")
                .into_any_element()
        } else if is_pending {
            div()
                .mt(px(5.0))
                .size(px(8.0))
                .rounded_full()
                .bg(palette.status_connecting)
                .flex_shrink_0()
                .into_any_element()
        } else if matches!(item.status, ConversationStatus::Running) {
            div()
                .mt(px(5.0))
                .size(px(7.0))
                .rounded_full()
                .bg(palette.status_connecting)
                .flex_shrink_0()
                .into_any_element()
        } else {
            div()
                .mt(px(5.0))
                .size(px(7.0))
                .rounded_full()
                .bg(palette.border)
                .flex_shrink_0()
                .into_any_element()
        };

        div()
            .id(("session-row", idx))
            .w_full()
            .relative()
            .px(px(8.0))
            .py(px(7.0))
            .rounded(px(6.0))
            .bg(row_bg)
            .hover(move |s| s.bg(row_hover_bg))
            .cursor(CursorStyle::PointingHand)
            .border_l_2()
            .border_color(if is_browsing {
                palette.accent
            } else if is_attached {
                palette.status_connected
            } else {
                gpui::transparent_black()
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if event.modifiers.platform {
                        // Cmd + Click: open session in a brand-new window (GEMINI.md §5.3)
                        if !is_pending {
                            this.emit_event(
                                WorkspaceEvent::OpenSessionInNewWindow(session_id_for_left.clone()),
                                window,
                                cx,
                            );
                        }
                    } else if event.click_count >= 2 {
                        // Double Click: actively attach to Tab 1 primary terminal
                        this.emit_event(
                            WorkspaceEvent::AttachSessionToPrimaryTerminal(
                                session_id_for_left.clone(),
                            ),
                            window,
                            cx,
                        );
                    } else {
                        // Single Click: switch browsing context ONLY, never interrupt Tab 1!
                        this.emit_event(
                            WorkspaceEvent::SelectBrowsingSession(session_id_for_left.clone()),
                            window,
                            cx,
                        );
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if is_pending {
                        return;
                    }
                    cx.stop_propagation();
                    this.emit_ui_request(
                        SessionsUiRequest::OpenSessionContextMenu {
                            session: session_for_right.clone(),
                            position: event.position,
                        },
                        window,
                        cx,
                    );
                }),
            )
            .flex()
            .items_start()
            .gap(px(7.0))
            .child(left_badge)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    // Row 1: Title + pin badge
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(gpui::rems(0.92))
                                    .font_weight(if is_attached || is_browsing {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(palette.text_primary)
                                    .child(title_display),
                            )
                            .when(item.pinned, |el| {
                                el.child(
                                    div()
                                        .text_size(gpui::rems(0.75))
                                        .text_color(palette.warning_fg)
                                        .flex_shrink_0()
                                        .child("★"),
                                )
                            }),
                    )
                    // Row 2: Project directory (or unbound label) + extra dirs count
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(gpui::rems(0.84))
                                    .text_color(if has_dir {
                                        palette.text_secondary
                                    } else {
                                        palette.text_muted
                                    })
                                    .child(dir_display),
                            )
                            .when(!item.extra_dirs.is_empty(), |el| {
                                el.child(
                                    div()
                                        .px(px(4.0))
                                        .rounded(px(3.0))
                                        .bg(palette.surface_bg)
                                        .text_size(gpui::rems(0.75))
                                        .text_color(palette.text_muted)
                                        .flex_shrink_0()
                                        .child(format!("+{}", item.extra_dirs.len())),
                                )
                            }),
                    )
                    // Row 3: Size & modified metadata
                    .when(!meta_line.is_empty(), |el| {
                        el.child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_size(gpui::rems(0.75))
                                .text_color(palette.text_muted)
                                .child(meta_line),
                        )
                    }),
            )
    }
}

impl Render for SessionsSidebarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_search_input(window, cx);
        if self.pending_focus_search {
            if let Some(input) = self.search_input.clone() {
                input.update(cx, |state, cx| state.focus(window, cx));
            }
            self.pending_focus_search = false;
        }

        let palette = self.palette;
        let dot_color = match self.status {
            ConnectionStatus::Connected => palette.status_connected,
            ConnectionStatus::Connecting => palette.status_connecting,
            ConnectionStatus::Disconnected(_) => palette.status_disconnected,
        };

        let filtered = filter_sessions(&self.sessions, &self.filter_query);

        let mut body = div()
            .id("sessions-list-scroll")
            .track_scroll(&self.scroll_handle)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(6.0))
            .py(px(6.0))
            .flex()
            .flex_col()
            .gap(px(3.0));

        // Error / missing-agy guidance banner
        if let Some(err) = &self.error_banner {
            let alert = palette.alert_colors(AlertTone::Caution);
            body = body.child(
                div()
                    .mx(px(2.0))
                    .mb(px(6.0))
                    .p(px(9.0))
                    .rounded(px(6.0))
                    .bg(alert.bg)
                    .border_1()
                    .border_color(alert.border)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(gpui::rems(0.84))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(alert.fg)
                            .child("无法加载 agy 会话列表"),
                    )
                    .child(
                        div()
                            .text_size(gpui::rems(0.84))
                            .text_color(palette.text_primary)
                            .child(err.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .child(
                                div()
                                    .id("sessions-retry-btn")
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(4.0))
                                    .bg(palette.surface_bg)
                                    .hover(move |s| s.bg(palette.surface_hover_bg))
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.84))
                                    .text_color(palette.text_primary)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.emit_event(
                                                WorkspaceEvent::RefreshSessions,
                                                window,
                                                cx,
                                            );
                                        }),
                                    )
                                    .child("重试"),
                            ),
                    ),
            );
        }

        if self.is_loading && filtered.is_empty() {
            body = body.child(
                div()
                    .px(px(8.0))
                    .py(px(16.0))
                    .text_size(gpui::rems(0.84))
                    .text_color(palette.text_muted)
                    .child("正在加载会话列表..."),
            );
        } else if filtered.is_empty() && self.error_banner.is_none() {
            let empty_msg = if !self.filter_query.trim().is_empty() {
                "没有匹配的会话"
            } else if matches!(self.status, ConnectionStatus::Connecting) {
                "等待 SSH 握手完成..."
            } else {
                "暂无会话，点击右上角 + 新建"
            };
            body = body.child(
                div()
                    .px(px(10.0))
                    .py(px(20.0))
                    .text_size(gpui::rems(0.84))
                    .text_color(palette.text_muted)
                    .child(empty_msg),
            );
        } else {
            for (idx, item) in filtered.iter().enumerate() {
                body = body.child(self.render_session_row(idx, item, cx));
            }
        }

        let search_row = if let Some(input) = &self.search_input {
            div()
                .px(px(8.0))
                .py(px(7.0))
                .border_b_1()
                .border_color(palette.border_subtle)
                .child(
                    Input::new(input)
                        .xsmall()
                        .cleanable(true)
                        .bg(palette.surface_bg),
                )
        } else {
            div()
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.sidebar_bg)
            .text_color(palette.text_primary)
            // Top bar: Host Switcher + Refresh + New Session (`+`)
            .child(
                div()
                    .h(px(42.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0))
                    .border_b_1()
                    .border_color(palette.border)
                    .child(
                        div()
                            .id("host-switcher-trigger")
                            .flex_1()
                            .min_w_0()
                            .px(px(7.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .bg(palette.surface_bg)
                            .hover(move |s| s.bg(palette.surface_hover_bg))
                            .cursor(CursorStyle::PointingHand)
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.emit_ui_request(
                                        SessionsUiRequest::ToggleHostSwitcher,
                                        window,
                                        cx,
                                    );
                                }),
                            )
                            .child(div().size(px(8.0)).rounded_full().flex_shrink_0().bg(dot_color))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(gpui::rems(0.92))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.text_primary)
                                    .child(self.host_id.display_label()),
                            )
                            .child(
                                div()
                                    .text_size(gpui::rems(0.75))
                                    .text_color(palette.text_muted)
                                    .flex_shrink_0()
                                    .child("▾"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .flex_shrink_0()
                            .child(
                                div()
                                    .id("sessions-refresh-btn")
                                    .px(px(6.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(palette.surface_bg)
                                    .hover(move |s| s.bg(palette.surface_hover_bg))
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.92))
                                    .text_color(palette.text_secondary)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.emit_event(
                                                WorkspaceEvent::RefreshSessions,
                                                window,
                                                cx,
                                            );
                                        }),
                                    )
                                    .child("↻"),
                            )
                            .child(
                                div()
                                    .id("sessions-new-btn")
                                    .px(px(7.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(palette.accent)
                                    .hover(move |s| s.opacity(0.9))
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.92))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(palette.on_accent_fg())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.emit_ui_request(
                                                SessionsUiRequest::OpenNewSessionModal,
                                                window,
                                                cx,
                                            );
                                        }),
                                    )
                                    .child("+"),
                            )
                            .child(
                                div()
                                    .id("app-menu-trigger")
                                    .px(px(6.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(palette.surface_bg)
                                    .hover(move |s| s.bg(palette.surface_hover_bg))
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.92))
                                    .text_color(palette.text_secondary)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.emit_ui_request(
                                                SessionsUiRequest::ToggleAppMenu,
                                                window,
                                                cx,
                                            );
                                        }),
                                    )
                                    .child("☰"),
                            ),
                    ),
            )
            // Live search input
            .child(search_row)
            // Session list
            .child(body)
            // Footer interaction hint
            .child(
                div()
                    .px(px(10.0))
                    .py(px(5.0))
                    .border_t_1()
                    .border_color(palette.border_subtle)
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(gpui::rems(0.75))
                    .text_color(palette.text_muted)
                    .child(format!("{} 个会话", filtered.len()))
                    .child("单击浏览 · 双击切入"),
            )
    }
}

/// Fluent builder trait helper for concise conditional rendering without extra imports.
trait WhenExt: Sized {
    fn when(self, condition: bool, f: impl FnOnce(Self) -> Self) -> Self {
        if condition {
            f(self)
        } else {
            self
        }
    }
}

impl<T> WhenExt for T {}

pub type NewSessionSubmitCallback =
    Arc<dyn Fn(AgyLaunchOptions, &mut Window, &mut App) + Send + Sync>;
pub type DialogCloseCallback = Arc<dyn Fn(&mut Window, &mut App) + Send + Sync>;
pub type HostSelectCallback = Arc<dyn Fn(HostId, bool, &mut Window, &mut App) + Send + Sync>;

/// Interactive `+ 新建会话` dialog view rendered in `WorkspaceView`'s top modal overlay (GEMINI.md §5.4).
pub struct NewSessionDialogView {
    host_id: HostId,
    palette: ThemePalette,
    recent_dirs: Vec<String>,
    project_dir_input: Entity<InputState>,
    model_input: Entity<InputState>,
    add_dir_input: Entity<InputState>,
    add_dirs: Vec<String>,
    mode: Option<AgyMode>,
    sandbox: bool,
    show_advanced: bool,
    validation_error: Option<String>,
    on_submit: NewSessionSubmitCallback,
    on_cancel: DialogCloseCallback,
    _subscriptions: Vec<Subscription>,
}

impl NewSessionDialogView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        host_id: HostId,
        default_dir: Option<String>,
        recent_dirs: Vec<String>,
        palette: ThemePalette,
        on_submit: NewSessionSubmitCallback,
        on_cancel: DialogCloseCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let placeholder = if host_id.is_ssh() {
            "输入远端工程目录绝对路径，例如 /home/ubuntu/project"
        } else {
            "选择或输入工程目录路径，例如 /Users/you/project"
        };

        let project_dir_input = cx.new(|cx| {
            let state = InputState::new(window, cx).placeholder(placeholder);
            if let Some(dir) = default_dir {
                state.default_value(dir)
            } else {
                state
            }
        });
        let model_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("默认模型（可选，如 gemini-2.5-pro）"));
        let add_dir_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("附加目录路径 (--add-dir)"));

        project_dir_input.update(cx, |s, cx| s.focus(window, cx));

        let sub = cx.subscribe_in(
            &project_dir_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        this.validation_error = None;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        this.try_submit(window, cx);
                    }
                    _ => {}
                }
            },
        );

        let add_sub = cx.subscribe_in(
            &add_dir_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.push_add_dir_from_input(window, cx);
                }
            },
        );

        Self {
            host_id,
            palette,
            recent_dirs,
            project_dir_input,
            model_input,
            add_dir_input,
            add_dirs: Vec::new(),
            mode: None,
            sandbox: false,
            show_advanced: false,
            validation_error: None,
            on_submit,
            on_cancel,
            _subscriptions: vec![sub, add_sub],
        }
    }

    pub fn set_palette(&mut self, palette: ThemePalette, cx: &mut Context<Self>) {
        self.palette = palette;
        cx.notify();
    }

    fn pick_local_directory(&mut self, for_add_dir: bool, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: for_add_dir,
            prompt: Some(SharedString::from(if for_add_dir {
                "选择附加目录 (--add-dir)"
            } else {
                "选择工程目录"
            })),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update_in(cx, |view, window, cx| {
                    if for_add_dir {
                        for p in paths {
                            let s = p.to_string_lossy().into_owned();
                            if !s.is_empty() && !view.add_dirs.contains(&s) {
                                view.add_dirs.push(s);
                            }
                        }
                    } else if let Some(first) = paths.into_iter().next() {
                        let s = first.to_string_lossy().into_owned();
                        view.project_dir_input
                            .update(cx, |input, cx| input.set_value(s, window, cx));
                        view.validation_error = None;
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn push_add_dir_from_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.add_dir_input.read(cx).value().trim().to_string();
        if !raw.is_empty() && !self.add_dirs.contains(&raw) {
            self.add_dirs.push(raw);
            self.add_dir_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            cx.notify();
        }
    }

    fn try_submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let project_dir = self.project_dir_input.read(cx).value().trim().to_string();
        if project_dir.is_empty() {
            self.validation_error = Some("请先填写或选择一个工程目录".to_string());
            cx.notify();
            return;
        }
        let pending_add = self.add_dir_input.read(cx).value().trim().to_string();
        let mut add_dirs = self.add_dirs.clone();
        if !pending_add.is_empty() && !add_dirs.contains(&pending_add) {
            add_dirs.push(pending_add);
        }
        let model = {
            let m = self.model_input.read(cx).value().trim().to_string();
            if m.is_empty() { None } else { Some(m) }
        };

        let opts = AgyLaunchOptions {
            project_dir: Some(project_dir),
            model,
            mode: self.mode,
            add_dirs,
            sandbox: self.sandbox,
            effort: None,
            project: None,
        };
        (self.on_submit)(opts, window, cx);
    }
}

impl Render for NewSessionDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let is_local = !self.host_id.is_ssh();

        let mode_choices: [(Option<AgyMode>, &str); 4] = [
            (None, "默认"),
            (Some(AgyMode::Auto), "auto"),
            (Some(AgyMode::Plan), "plan"),
            (Some(AgyMode::AcceptEdits), "accept-edits"),
        ];

        div()
            .id("new-session-modal-card")
            .w(px(500.0))
            .max_w(px(540.0))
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
                                    .child("新建 agy 会话"),
                            )
                            .child(
                                div()
                                    .text_size(gpui::rems(0.84))
                                    .text_color(palette.text_secondary)
                                    .child(format!("目标主机: {}", self.host_id.display_label())),
                            ),
                    )
                    .child(
                        div()
                            .id("new-session-close-x")
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .hover(move |s| s.bg(palette.surface_hover_bg))
                            .cursor(CursorStyle::PointingHand)
                            .text_size(gpui::rems(0.92))
                            .text_color(palette.text_secondary)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    (this.on_cancel)(window, cx);
                                }),
                            )
                            .child("✕"),
                    ),
            )
            // Project Directory (required)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(gpui::rems(0.92))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_primary)
                            .child("工程目录 *"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .child(Input::new(&self.project_dir_input).small().cleanable(true)),
                            )
                            .when(is_local, |el| {
                                el.child(
                                    div()
                                        .id("new-session-pick-dir")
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
                                            cx.listener(|this, _, window, cx| {
                                                this.pick_local_directory(false, window, cx);
                                            }),
                                        )
                                        .child("选择目录..."),
                                )
                            }),
                    )
                    .when(self.validation_error.is_some(), |el| {
                        el.child(
                            div()
                                .text_size(gpui::rems(0.84))
                                .text_color(palette.danger_fg)
                                .child(self.validation_error.clone().unwrap_or_default()),
                        )
                    })
                    // Recent directories suggestions
                    .when(!self.recent_dirs.is_empty(), |el| {
                        let mut chips = div().flex().flex_wrap().gap(px(5.0)).pt(px(2.0));
                        for (idx, dir) in self.recent_dirs.iter().take(6).enumerate() {
                            let dir_clone = dir.clone();
                            let short = shorten_home_path(dir, None);
                            chips = chips.child(
                                div()
                                    .id(("recent-dir-chip", idx))
                                    .px(px(7.0))
                                    .py(px(3.0))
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
                                            this.project_dir_input.update(cx, |inp, cx| {
                                                inp.set_value(dir_clone.clone(), window, cx);
                                            });
                                            this.validation_error = None;
                                            cx.notify();
                                        }),
                                    )
                                    .child(short),
                            );
                        }
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_size(gpui::rems(0.75))
                                        .text_color(palette.text_muted)
                                        .child("最近使用的目录"),
                                )
                                .child(chips),
                        )
                    }),
            )
            // Collapsible advanced public CLI flags
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .border_t_1()
                    .border_color(palette.border_subtle)
                    .pt(px(10.0))
                    .child(
                        div()
                            .id("new-session-toggle-advanced")
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .cursor(CursorStyle::PointingHand)
                            .text_size(gpui::rems(0.92))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_secondary)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.show_advanced = !this.show_advanced;
                                    cx.notify();
                                }),
                            )
                            .child(if self.show_advanced { "▾" } else { "▸" })
                            .child("高级启动参数 (--model / --mode / --add-dir / --sandbox)"),
                    )
                    .when(self.show_advanced, |el| {
                        let mut mode_row = div().flex().items_center().gap(px(6.0));
                        for (idx, (mode_val, label)) in mode_choices.iter().enumerate() {
                            let active = self.mode == *mode_val;
                            let mv = *mode_val;
                            mode_row = mode_row.child(
                                div()
                                    .id(("mode-opt", idx))
                                    .px(px(9.0))
                                    .py(px(4.0))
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
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.84))
                                    .text_color(if active {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.mode = mv;
                                            cx.notify();
                                        }),
                                    )
                                    .child(*label),
                            );
                        }

                        let mut add_dirs_list = div().flex().flex_col().gap(px(4.0));
                        for (idx, dir) in self.add_dirs.iter().enumerate() {
                            let dir_text = dir.clone();
                            add_dirs_list = add_dirs_list.child(
                                div()
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(5.0))
                                    .bg(palette.surface_bg)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_size(gpui::rems(0.84))
                                            .text_color(palette.text_primary)
                                            .child(dir_text),
                                    )
                                    .child(
                                        div()
                                            .id(("remove-add-dir", idx))
                                            .px(px(4.0))
                                            .cursor(CursorStyle::PointingHand)
                                            .text_size(gpui::rems(0.84))
                                            .text_color(palette.text_muted)
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    if idx < this.add_dirs.len() {
                                                        this.add_dirs.remove(idx);
                                                        cx.notify();
                                                    }
                                                }),
                                            )
                                            .child("×"),
                                    ),
                            );
                        }

                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(10.0))
                                // --model
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.0))
                                        .child(
                                            div()
                                                .text_size(gpui::rems(0.84))
                                                .text_color(palette.text_secondary)
                                                .child("模型 (--model)"),
                                        )
                                        .child(Input::new(&self.model_input).small().cleanable(true)),
                                )
                                // --mode
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.0))
                                        .child(
                                            div()
                                                .text_size(gpui::rems(0.84))
                                                .text_color(palette.text_secondary)
                                                .child("权限模式 (--mode)"),
                                        )
                                        .child(mode_row),
                                )
                                // --add-dir
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(5.0))
                                        .child(
                                            div()
                                                .text_size(gpui::rems(0.84))
                                                .text_color(palette.text_secondary)
                                                .child("附加工作目录 (--add-dir，可多项)"),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(
                                                    div().flex_1().child(
                                                        Input::new(&self.add_dir_input).small(),
                                                    ),
                                                )
                                                .child(
                                                    div()
                                                        .id("add-dir-append-btn")
                                                        .px(px(8.0))
                                                        .py(px(5.0))
                                                        .rounded(px(5.0))
                                                        .bg(palette.surface_bg)
                                                        .hover(move |s| {
                                                            s.bg(palette.surface_hover_bg)
                                                        })
                                                        .border_1()
                                                        .border_color(palette.border)
                                                        .cursor(CursorStyle::PointingHand)
                                                        .text_size(gpui::rems(0.84))
                                                        .text_color(palette.text_primary)
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(|this, _, window, cx| {
                                                                this.push_add_dir_from_input(
                                                                    window, cx,
                                                                );
                                                            }),
                                                        )
                                                        .child("添加"),
                                                )
                                                .when(is_local, |btn_el| {
                                                    btn_el.child(
                                                        div()
                                                            .id("add-dir-pick-btn")
                                                            .px(px(8.0))
                                                            .py(px(5.0))
                                                            .rounded(px(5.0))
                                                            .bg(palette.surface_bg)
                                                            .hover(move |s| {
                                                                s.bg(palette.surface_hover_bg)
                                                            })
                                                            .border_1()
                                                            .border_color(palette.border)
                                                            .cursor(CursorStyle::PointingHand)
                                                            .text_size(gpui::rems(0.84))
                                                            .text_color(palette.text_primary)
                                                            .on_mouse_down(
                                                                MouseButton::Left,
                                                                cx.listener(|this, _, window, cx| {
                                                                    this.pick_local_directory(
                                                                        true, window, cx,
                                                                    );
                                                                }),
                                                            )
                                                            .child("浏览..."),
                                                    )
                                                }),
                                        )
                                        .when(!self.add_dirs.is_empty(), |l| l.child(add_dirs_list)),
                                )
                                // --sandbox
                                .child(
                                    div()
                                        .id("new-session-sandbox-toggle")
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .cursor(CursorStyle::PointingHand)
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.sandbox = !this.sandbox;
                                                cx.notify();
                                            }),
                                        )
                                        .child(
                                            div()
                                                .size(px(15.0))
                                                .rounded(px(4.0))
                                                .bg(if self.sandbox {
                                                    palette.accent
                                                } else {
                                                    palette.surface_bg
                                                })
                                                .border_1()
                                                .border_color(if self.sandbox {
                                                    palette.accent
                                                } else {
                                                    palette.border
                                                })
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(gpui::rems(0.75))
                                                .text_color(palette.on_accent_fg())
                                                .child(if self.sandbox { "✓" } else { "" }),
                                        )
                                        .child(
                                            div()
                                                .text_size(gpui::rems(0.92))
                                                .text_color(palette.text_primary)
                                                .child("启用沙箱模式 (--sandbox)"),
                                        ),
                                ),
                        )
                    }),
            )
            // Footer buttons
            .child(
                div()
                    .pt(px(6.0))
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("new-session-cancel-btn")
                            .px(px(12.0))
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
                                cx.listener(|this, _, window, cx| {
                                    (this.on_cancel)(window, cx);
                                }),
                            )
                            .child("取消"),
                    )
                    .child(
                        div()
                            .id("new-session-submit-btn")
                            .px(px(14.0))
                            .py(px(6.0))
                            .rounded(px(6.0))
                            .bg(palette.accent)
                            .hover(move |s| s.opacity(0.92))
                            .cursor(CursorStyle::PointingHand)
                            .text_size(gpui::rems(0.92))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.on_accent_fg())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.try_submit(window, cx);
                                }),
                            )
                            .child("启动新会话"),
                    ),
            )
    }
}

/// Interactive Host Switcher dropdown popover rendered in `WorkspaceView`'s overlay layer (GEMINI.md §3.3).
pub struct HostSwitcherPopoverView {
    current_host: HostId,
    ssh_hosts: Vec<SshHostEntry>,
    recent_ssh_targets: Vec<String>,
    show_custom_input: bool,
    custom_ssh_input: Entity<InputState>,
    custom_error: Option<String>,
    palette: ThemePalette,
    on_select: HostSelectCallback,
    on_close: DialogCloseCallback,
    _subscriptions: Vec<Subscription>,
}

impl HostSwitcherPopoverView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        current_host: HostId,
        ssh_hosts: Vec<SshHostEntry>,
        recent_ssh_targets: Vec<String>,
        palette: ThemePalette,
        on_select: HostSelectCallback,
        on_close: DialogCloseCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let custom_ssh_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("user@host[:port] 或 SSH 别名"));
        let sub = cx.subscribe_in(
            &custom_ssh_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.custom_error = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.submit_custom_host(false, window, cx);
                }
                _ => {}
            },
        );

        Self {
            current_host,
            ssh_hosts,
            recent_ssh_targets,
            show_custom_input: false,
            custom_ssh_input,
            custom_error: None,
            palette,
            on_select,
            on_close,
            _subscriptions: vec![sub],
        }
    }

    pub fn set_palette(&mut self, palette: ThemePalette, cx: &mut Context<Self>) {
        self.palette = palette;
        cx.notify();
    }

    fn submit_custom_host(&mut self, in_new_window: bool, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.custom_ssh_input.read(cx).value().trim().to_string();
        match validate_ssh_target(&raw) {
            Ok(normalized) => {
                (self.on_select)(HostId::Ssh(normalized), in_new_window, window, cx);
            }
            Err(msg) => {
                self.custom_error = Some(msg);
                cx.notify();
            }
        }
    }
}

impl Render for HostSwitcherPopoverView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let is_local_active = !self.current_host.is_ssh();

        let ssh_aliases: std::collections::HashSet<&str> =
            self.ssh_hosts.iter().map(|h| h.alias.as_str()).collect();
        let dedup_recent: Vec<String> = self
            .recent_ssh_targets
            .iter()
            .filter(|t| !ssh_aliases.contains(t.as_str()))
            .cloned()
            .collect();

        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .max_h(px(340.0))
            .id("host-switcher-scroll")
            .overflow_y_scroll();

        // 1. Local host
        list = list.child(self.render_host_row(
            "host-item-local",
            "Local（本机）".to_string(),
            Some("macOS 本地环境".to_string()),
            HostId::Local,
            is_local_active,
            cx,
        ));

        // 2. ~/.ssh/config hosts
        if !self.ssh_hosts.is_empty() {
            list = list.child(
                div()
                    .px(px(8.0))
                    .pt(px(8.0))
                    .pb(px(3.0))
                    .text_size(gpui::rems(0.75))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_muted)
                    .child("SSH CONFIG (~/.ssh/config)"),
            );
            for (idx, entry) in self.ssh_hosts.iter().enumerate() {
                let target = HostId::Ssh(entry.alias.clone());
                let active = self.current_host == target;
                let subtitle = format_ssh_entry_subtitle(entry);
                list = list.child(self.render_host_row(
                    ("host-item-ssh", idx),
                    entry.alias.clone(),
                    subtitle,
                    target,
                    active,
                    cx,
                ));
            }
        }

        // 3. Recent quick-connect SSH targets
        if !dedup_recent.is_empty() {
            list = list.child(
                div()
                    .px(px(8.0))
                    .pt(px(8.0))
                    .pb(px(3.0))
                    .text_size(gpui::rems(0.75))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_muted)
                    .child("最近快速连接"),
            );
            for (idx, raw_target) in dedup_recent.iter().enumerate() {
                let target = HostId::Ssh(raw_target.clone());
                let active = self.current_host == target;
                list = list.child(self.render_host_row(
                    ("host-item-recent", idx),
                    raw_target.clone(),
                    Some("快速连接".to_string()),
                    target,
                    active,
                    cx,
                ));
            }
        }

        div()
            .id("host-switcher-popover")
            .w(px(286.0))
            .rounded(px(8.0))
            .bg(palette.elevated_bg())
            .border_1()
            .border_color(palette.popover_border())
            .p(px(6.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(list)
            // 4. "+ 连接新 SSH 主机..."
            .child(
                div()
                    .mt(px(4.0))
                    .pt(px(6.0))
                    .border_t_1()
                    .border_color(palette.border_subtle)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("host-add-custom-toggle")
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(5.0))
                            .hover(move |s| s.bg(palette.surface_hover_bg))
                            .cursor(CursorStyle::PointingHand)
                            .text_size(gpui::rems(0.92))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.accent)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.show_custom_input = !this.show_custom_input;
                                    if this.show_custom_input {
                                        this.custom_ssh_input
                                            .update(cx, |inp, cx| inp.focus(window, cx));
                                    }
                                    cx.notify();
                                }),
                            )
                            .child("+ 连接新 SSH 主机..."),
                    )
                    .when(self.show_custom_input, |el| {
                        el.child(
                            div()
                                .px(px(4.0))
                                .pb(px(4.0))
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(Input::new(&self.custom_ssh_input).xsmall())
                                .when(self.custom_error.is_some(), |err_el| {
                                    err_el.child(
                                        div()
                                            .text_size(gpui::rems(0.75))
                                            .text_color(palette.danger_fg)
                                            .child(self.custom_error.clone().unwrap_or_default()),
                                    )
                                })
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .id("host-custom-new-win")
                                                .px(px(8.0))
                                                .py(px(4.0))
                                                .rounded(px(4.0))
                                                .bg(palette.surface_bg)
                                                .hover(move |s| s.bg(palette.surface_hover_bg))
                                                .cursor(CursorStyle::PointingHand)
                                                .text_size(gpui::rems(0.84))
                                                .text_color(palette.text_primary)
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, window, cx| {
                                                        this.submit_custom_host(true, window, cx);
                                                    }),
                                                )
                                                .child("新窗口"),
                                        )
                                        .child(
                                            div()
                                                .id("host-custom-connect")
                                                .px(px(10.0))
                                                .py(px(4.0))
                                                .rounded(px(4.0))
                                                .bg(palette.accent)
                                                .hover(move |s| s.opacity(0.9))
                                                .cursor(CursorStyle::PointingHand)
                                                .text_size(gpui::rems(0.84))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(palette.on_accent_fg())
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, window, cx| {
                                                        this.submit_custom_host(false, window, cx);
                                                    }),
                                                )
                                                .child("连接"),
                                        ),
                                ),
                        )
                    }),
            )
    }
}

impl HostSwitcherPopoverView {
    fn render_host_row(
        &self,
        id: impl Into<gpui::ElementId>,
        title: String,
        subtitle: Option<String>,
        host: HostId,
        active: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let host_for_switch = host.clone();
        let host_for_win = host.clone();
        let win_btn_id = SharedString::from(format!("open-host-win-{}", host.storage_key()));

        div()
            .id(id)
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(5.0))
            .bg(if active {
                palette.surface_active_bg
            } else {
                gpui::transparent_black()
            })
            .hover(move |s| {
                s.bg(if active {
                    palette.surface_active_bg
                } else {
                    palette.surface_hover_bg
                })
            })
            .cursor(CursorStyle::PointingHand)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    if host_for_switch == this.current_host {
                        (this.on_close)(window, cx);
                    } else {
                        (this.on_select)(host_for_switch.clone(), false, window, cx);
                    }
                }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .text_size(gpui::rems(0.92))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(palette.text_primary)
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(title),
                            )
                            .when(active, |el| {
                                el.child(
                                    div()
                                        .text_size(gpui::rems(0.75))
                                        .text_color(palette.status_connected)
                                        .child("✓"),
                                )
                            }),
                    )
                    .when(subtitle.is_some(), |el| {
                        el.child(
                            div()
                                .text_size(gpui::rems(0.75))
                                .text_color(palette.text_muted)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(subtitle.unwrap_or_default()),
                        )
                    }),
            )
            .child(
                div()
                    .id(win_btn_id)
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(palette.surface_bg)
                    .hover(move |s| s.bg(palette.accent_soft_bg))
                    .cursor(CursorStyle::PointingHand)
                    .text_size(gpui::rems(0.75))
                    .text_color(palette.text_secondary)
                    .flex_shrink_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            (this.on_select)(host_for_win.clone(), true, window, cx);
                        }),
                    )
                    .child("新窗口"),
            )
    }
}

/// Filters sessions by title or bound `project_dir` (case-insensitive, GEMINI.md §5.5).
pub fn filter_sessions<'a>(
    sessions: &'a [SessionViewItem],
    query: &str,
) -> Vec<&'a SessionViewItem> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return sessions.iter().collect();
    }
    sessions
        .iter()
        .filter(|s| {
            s.title.to_ascii_lowercase().contains(&q)
                || s.id.to_ascii_lowercase().contains(&q)
                || s.project_dir
                    .as_deref()
                    .is_some_and(|d| d.to_ascii_lowercase().contains(&q))
        })
        .collect()
}

/// Shortens `$HOME` prefix to `~` for clean display in narrow sidebars.
pub fn shorten_home_path(path: &str, home_dir: Option<&str>) -> String {
    let fallback_home = dirs::home_dir().map(|p| p.to_string_lossy().into_owned());
    let home = home_dir
        .map(str::to_string)
        .or(fallback_home)
        .unwrap_or_default();
    let trimmed_home = home.trim_end_matches('/');
    if !trimmed_home.is_empty() {
        if path == trimmed_home {
            return "~".to_string();
        }
        if let Some(rest) = path.strip_prefix(trimmed_home) {
            if rest.starts_with('/') {
                return format!("~{rest}");
            }
        }
    }
    path.to_string()
}

/// Validates and normalizes quick-connect SSH targets (`alias`, `user@host`, `user@host:port`, `host:port`).
pub fn validate_ssh_target(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请输入 SSH 主机地址（如 user@host 或 host:port）".to_string());
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err("SSH 主机地址不能包含空格".to_string());
    }
    if trimmed.starts_with('-') {
        return Err("SSH 主机地址不能以 '-' 开头".to_string());
    }
    // Check optional :port suffix (excluding IPv6 bracket notation or bare alias)
    if let Some((host_part, port_part)) = trimmed.rsplit_once(':') {
        if !host_part.contains('[') && !host_part.contains(']') {
            if port_part.is_empty() || port_part.parse::<u16>().is_err() {
                return Err("端口号必须是 1~65535 之间的数字".to_string());
            }
            if host_part.is_empty() || host_part.ends_with('@') {
                return Err("主机名不能为空".to_string());
            }
        }
    }
    Ok(trimmed.to_string())
}

fn short_session_id(id: &str) -> String {
    id.chars().take(8).collect()
}

fn format_ssh_entry_subtitle(entry: &SshHostEntry) -> Option<String> {
    let mut parts = String::new();
    if let Some(u) = &entry.user {
        parts.push_str(u);
        parts.push('@');
    }
    if let Some(h) = &entry.hostname {
        parts.push_str(h);
    }
    if let Some(p) = entry.port {
        if !parts.is_empty() {
            parts.push(':');
            parts.push_str(&p.to_string());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(id: &str, title: &str, dir: Option<&str>) -> SessionViewItem {
        SessionViewItem {
            id: id.to_string(),
            title: title.to_string(),
            size_display: "2.1 MB".to_string(),
            modified_display: "2026-11-29 12:00".to_string(),
            status: ConversationStatus::Idle,
            project_dir: dir.map(str::to_string),
            extra_dirs: Vec::new(),
            pinned: false,
            is_attached: false,
            is_browsing: false,
            is_pending: false,
        }
    }

    #[test]
    fn filter_sessions_matches_title_and_project_dir() {
        let list = vec![
            sample_item("id-1", "重构鉴权模块", Some("/Users/dev/proj/auth-service")),
            sample_item("id-2", "Fix SSH reconnect", Some("/Users/dev/proj/agyer")),
            sample_item("id-3", "无绑定笔记", None),
        ];

        assert_eq!(filter_sessions(&list, "").len(), 3);
        assert_eq!(filter_sessions(&list, "鉴权").len(), 1);
        assert_eq!(filter_sessions(&list, "AGYER").len(), 1);
        assert_eq!(filter_sessions(&list, "auth-service")[0].id, "id-1");
        assert!(filter_sessions(&list, "nonexistent").is_empty());
    }

    #[test]
    fn shorten_home_path_replaces_prefix() {
        assert_eq!(
            shorten_home_path("/Users/alice/work/agyer", Some("/Users/alice")),
            "~/work/agyer"
        );
        assert_eq!(shorten_home_path("/Users/alice", Some("/Users/alice")), "~");
        assert_eq!(
            shorten_home_path("/Users/alice2/work", Some("/Users/alice")),
            "/Users/alice2/work"
        );
    }

    #[test]
    fn validate_ssh_target_accepts_valid_and_rejects_bad() {
        assert_eq!(
            validate_ssh_target("ubuntu@10.0.0.8:2222").unwrap(),
            "ubuntu@10.0.0.8:2222"
        );
        assert_eq!(validate_ssh_target("prod-gpu").unwrap(), "prod-gpu");
        assert!(validate_ssh_target("").is_err());
        assert!(validate_ssh_target("host with space").is_err());
        assert!(validate_ssh_target("-oProxyCommand=bad").is_err());
        assert!(validate_ssh_target("ubuntu@host:abc").is_err());
    }
}
