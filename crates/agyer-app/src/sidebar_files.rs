use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use agyer_core::backend::HostId;
use agyer_core::fs_guard::{DirEntry, DirListing};
use gpui::{
    div, px, App, AppContext, Context, CursorStyle, Entity, ExternalPaths, FontWeight, Hsla,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Render, ScrollHandle,
    StatefulInteractiveElement, Styled, Subscription, Window,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::Sizable as _;

use crate::app_types::{OpenFileRequest, WorkspaceEvent, WorkspaceEventCallback};
use crate::theme::ThemePalette;

pub type LoadDirCallback = Arc<dyn Fn(String, &mut Window, &mut App) + Send + Sync>;
pub type BindDirCallback = Arc<dyn Fn(Option<String>, &mut Window, &mut App) + Send + Sync>;
pub type ToggleHiddenCallback = Arc<dyn Fn(bool, &mut Window, &mut App) + Send + Sync>;

/// Flattened row rendered inside either the Brain or Workspace tree pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlatTreeRow {
    Entry {
        entry: DirEntry,
        depth: usize,
        is_expanded: bool,
        is_loading: bool,
    },
    Loading {
        parent_path: String,
        depth: usize,
    },
    TruncatedBanner {
        parent_path: String,
        total_count: usize,
        depth: usize,
    },
    DirError {
        parent_path: String,
        message: String,
        depth: usize,
    },
}

/// Column 2: Dual directory tree browser (Upper: `brain/<id>`, Lower: workspace + `--add-dir`),
/// toolbar (`[切入终端]`, `[↻]`, `[.*]`), live filename filter, lazy expansion, large-dir
/// truncation banner, and unbound workspace card with Finder drag-and-drop (GEMINI.md §6).
pub struct FilesSidebarView {
    host_id: HostId,
    browsing_session_id: Option<String>,
    browsing_session_title: Option<String>,
    is_pending_session: bool,
    show_attach_button: bool,
    show_hidden_files: bool,
    filter_query: String,
    brain_root: Option<String>,
    project_roots: Vec<String>,
    brain_listing: Option<DirListing>,
    project_listing: Option<DirListing>,
    /// Cached directory listings by full directory path (covers brain root, all project roots, and expanded subdirs).
    dir_cache: HashMap<String, DirListing>,
    expanded_dirs: HashSet<String>,
    loading_dirs: HashSet<String>,
    dir_errors: HashMap<String, String>,
    brain_section_expanded: bool,
    project_section_expanded: bool,
    selected_file_path: Option<String>,
    palette: ThemePalette,
    on_event: Option<WorkspaceEventCallback>,
    on_request_load_dir: Option<LoadDirCallback>,
    on_request_bind_dir: Option<BindDirCallback>,
    on_toggle_hidden: Option<ToggleHiddenCallback>,
    filter_input: Option<Entity<InputState>>,
    brain_scroll: ScrollHandle,
    project_scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl FilesSidebarView {
    pub fn new(show_hidden_files: bool, palette: ThemePalette, _cx: &mut Context<Self>) -> Self {
        Self {
            host_id: HostId::Local,
            browsing_session_id: None,
            browsing_session_title: None,
            is_pending_session: false,
            show_attach_button: false,
            show_hidden_files,
            filter_query: String::new(),
            brain_root: None,
            project_roots: Vec::new(),
            brain_listing: None,
            project_listing: None,
            dir_cache: HashMap::new(),
            expanded_dirs: HashSet::new(),
            loading_dirs: HashSet::new(),
            dir_errors: HashMap::new(),
            brain_section_expanded: true,
            project_section_expanded: true,
            selected_file_path: None,
            palette,
            on_event: None,
            on_request_load_dir: None,
            on_request_bind_dir: None,
            on_toggle_hidden: None,
            filter_input: None,
            brain_scroll: ScrollHandle::new(),
            project_scroll: ScrollHandle::new(),
            _subscriptions: Vec::new(),
        }
    }

    pub fn set_on_event(&mut self, cb: WorkspaceEventCallback) {
        self.on_event = Some(cb);
    }

    pub fn set_on_request_load_dir(&mut self, cb: LoadDirCallback) {
        self.on_request_load_dir = Some(cb);
    }

    pub fn set_on_request_bind_dir(&mut self, cb: BindDirCallback) {
        self.on_request_bind_dir = Some(cb);
    }

    pub fn set_on_toggle_hidden(&mut self, cb: ToggleHiddenCallback) {
        self.on_toggle_hidden = Some(cb);
    }

    pub fn set_palette(&mut self, palette: ThemePalette, cx: &mut Context<Self>) {
        self.palette = palette;
        cx.notify();
    }

    pub fn set_host_context(
        &mut self,
        host_id: HostId,
        browsing_session_id: Option<String>,
        is_pending_session: bool,
        cx: &mut Context<Self>,
    ) {
        let host_changed = self.host_id != host_id;
        let session_changed = self.browsing_session_id != browsing_session_id;
        self.host_id = host_id;
        self.browsing_session_id = browsing_session_id;
        self.is_pending_session = is_pending_session;
        if host_changed {
            self.dir_cache.clear();
            self.expanded_dirs.clear();
            self.loading_dirs.clear();
            self.dir_errors.clear();
            self.selected_file_path = None;
        } else if session_changed {
            self.dir_errors.clear();
        }
        cx.notify();
    }

    pub fn set_browsing_context(
        &mut self,
        session_title: Option<String>,
        show_attach_button: bool,
        brain_root: Option<String>,
        project_roots: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let roots_changed = self.brain_root != brain_root || self.project_roots != project_roots;
        self.browsing_session_title = session_title;
        self.show_attach_button = show_attach_button;
        self.brain_root = brain_root.clone();
        self.project_roots = project_roots.clone();
        if roots_changed {
            if let Some(br) = brain_root {
                self.expanded_dirs.insert(br);
            }
            for root in project_roots {
                self.expanded_dirs.insert(root);
            }
            self.dir_errors.clear();
        }
        cx.notify();
    }

    pub fn set_brain_listing(&mut self, listing: Option<DirListing>, cx: &mut Context<Self>) {
        if let Some(ref l) = listing {
            self.loading_dirs.remove(&l.dir_path);
            self.dir_errors.remove(&l.dir_path);
            self.dir_cache.insert(l.dir_path.clone(), l.clone());
        } else if let Some(ref root) = self.brain_root {
            self.loading_dirs.remove(root);
            self.dir_cache.remove(root);
        }
        self.brain_listing = listing;
        cx.notify();
    }

    pub fn set_project_listing(&mut self, listing: Option<DirListing>, cx: &mut Context<Self>) {
        if let Some(ref l) = listing {
            self.loading_dirs.remove(&l.dir_path);
            self.dir_errors.remove(&l.dir_path);
            self.dir_cache.insert(l.dir_path.clone(), l.clone());
        }
        self.project_listing = listing;
        cx.notify();
    }

    pub fn set_dir_listing(&mut self, listing: DirListing, cx: &mut Context<Self>) {
        let path = listing.dir_path.clone();
        self.loading_dirs.remove(&path);
        self.dir_errors.remove(&path);
        if self.brain_root.as_deref() == Some(path.as_str()) {
            self.brain_listing = Some(listing.clone());
        }
        if self.project_roots.first().map(String::as_str) == Some(path.as_str()) {
            self.project_listing = Some(listing.clone());
        }
        self.dir_cache.insert(path, listing);
        cx.notify();
    }

    pub fn set_dir_loading(&mut self, dir_path: String, loading: bool, cx: &mut Context<Self>) {
        if loading {
            self.loading_dirs.insert(dir_path);
        } else {
            self.loading_dirs.remove(&dir_path);
        }
        cx.notify();
    }

    pub fn set_dir_error(&mut self, dir_path: String, err: Option<String>, cx: &mut Context<Self>) {
        self.loading_dirs.remove(&dir_path);
        match err {
            Some(msg) => {
                self.dir_errors.insert(dir_path, msg);
            }
            None => {
                self.dir_errors.remove(&dir_path);
            }
        }
        cx.notify();
    }

    #[allow(dead_code)]
    pub fn set_show_hidden_files(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_hidden_files = show;
        cx.notify();
    }

    pub fn set_selected_file(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        self.selected_file_path = path;
        cx.notify();
    }

    /// Returns all currently expanded directory paths (used by FSEvents watcher & refresh).
    pub fn expanded_dirs(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.brain_section_expanded {
            if let Some(root) = &self.brain_root {
                out.push(root.clone());
                for p in &self.expanded_dirs {
                    if p != root && p.starts_with(root) {
                        out.push(p.clone());
                    }
                }
            }
        }
        if self.project_section_expanded {
            for root in &self.project_roots {
                if !out.contains(root) {
                    out.push(root.clone());
                }
                for p in &self.expanded_dirs {
                    if p != root && p.starts_with(root) && !out.contains(p) {
                        out.push(p.clone());
                    }
                }
            }
        }
        out
    }

    pub fn is_brain_section_expanded(&self) -> bool {
        self.brain_section_expanded && self.brain_root.is_some()
    }

    pub fn brain_root(&self) -> Option<&str> {
        self.brain_root.as_deref()
    }

    fn ensure_filter_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter_input.is_some() {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("过滤文件名..."));
        let sub = cx.subscribe_in(&input, window, |this, state, event: &InputEvent, _win, cx| {
            if matches!(event, InputEvent::Change) {
                this.filter_query = state.read(cx).value().to_string();
                cx.notify();
            }
        });
        self._subscriptions.push(sub);
        self.filter_input = Some(input);
    }

    fn toggle_dir(&mut self, dir_path: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.expanded_dirs.contains(&dir_path) {
            self.expanded_dirs.remove(&dir_path);
            cx.notify();
            return;
        }
        self.expanded_dirs.insert(dir_path.clone());
        // Lazy-load directory contents if not cached yet (essential for SSH per GEMINI.md §6.2)
        if !self.dir_cache.contains_key(&dir_path) {
            self.loading_dirs.insert(dir_path.clone());
            if let Some(cb) = &self.on_request_load_dir {
                let cb = cb.clone();
                let dir = dir_path.clone();
                // Defer: `load_directory` re-borrows this sidebar while it is still leased
                // by the click handler (avoids gpui double-lease panic).
                window.defer(cx, move |window, cx| cb(dir, window, cx));
            }
        }
        cx.notify();
    }

    fn emit_event(&self, event: WorkspaceEvent, window: &mut Window, cx: &mut App) {
        if let Some(cb) = &self.on_event {
            let cb = cb.clone();
            // Defer so the emitting sidebar's entity is returned to the app before the
            // workspace handler mutates it again (avoids gpui double-lease panic).
            window.defer(cx, move |window, cx| cb(event, window, cx));
        }
    }

    fn render_tree_row(
        &self,
        scope_prefix: &'static str,
        idx: usize,
        row: FlatTreeRow,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;

        match row {
            FlatTreeRow::Entry {
                entry,
                depth,
                is_expanded,
                is_loading,
            } => {
                let indent = px((depth as f32) * 14.0 + 6.0);
                let is_selected = self
                    .selected_file_path
                    .as_deref()
                    .is_some_and(|p| p == entry.path);
                let is_dimmed = entry.is_ignored || entry.is_hidden;
                let entry_path = entry.path.clone();
                let is_dir = entry.is_dir;

                let (badge_text, badge_color) = if is_dir {
                    (
                        if is_expanded { "▾" } else { "▸" },
                        if is_dimmed {
                            palette.text_muted
                        } else {
                            palette.text_secondary
                        },
                    )
                } else {
                    file_badge(&entry.name, palette)
                };

                let folder_icon_color = if is_dimmed {
                    palette.text_muted
                } else {
                    palette.accent
                };

                let text_color = if is_selected {
                    palette.text_primary
                } else if is_dimmed {
                    palette.text_muted
                } else {
                    palette.text_primary
                };

                div()
                    .id((scope_prefix, idx))
                    .w_full()
                    .pl(indent)
                    .pr(px(8.0))
                    .py(px(3.5))
                    .rounded(px(4.0))
                    .bg(if is_selected {
                        palette.surface_active_bg
                    } else {
                        gpui::transparent_black()
                    })
                    .hover(move |s| {
                        s.bg(if is_selected {
                            palette.surface_active_bg
                        } else {
                            palette.surface_hover_bg
                        })
                    })
                    .cursor(CursorStyle::PointingHand)
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            if is_dir {
                                this.toggle_dir(entry_path.clone(), window, cx);
                            } else {
                                this.selected_file_path = Some(entry_path.clone());
                                cx.notify();
                                this.emit_event(
                                    WorkspaceEvent::OpenFile(OpenFileRequest::new(
                                        entry_path.clone(),
                                    )),
                                    window,
                                    cx,
                                );
                            }
                        }),
                    )
                    .child(
                        div()
                            .w(px(14.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .text_size(gpui::rems(if is_dir { 0.80 } else { 0.72 }))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(badge_color)
                            .child(badge_text),
                    )
                    .when(is_dir, |el| {
                        el.child(
                            div()
                                .text_size(gpui::rems(0.75))
                                .text_color(folder_icon_color)
                                .flex_shrink_0()
                                .child(if is_expanded { "📂" } else { "📁" }),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(gpui::rems(0.92))
                            .text_color(text_color)
                            .child(entry.name),
                    )
                    .when(is_loading, |el| {
                        el.child(
                            div()
                                .text_size(gpui::rems(0.75))
                                .text_color(palette.text_muted)
                                .flex_shrink_0()
                                .child("..."),
                        )
                    })
                    .into_any_element()
            }
            FlatTreeRow::Loading { depth, .. } => div()
                .pl(px((depth as f32) * 14.0 + 24.0))
                .py(px(3.0))
                .text_size(gpui::rems(0.84))
                .text_color(palette.text_muted)
                .child("加载中...")
                .into_any_element(),
            FlatTreeRow::TruncatedBanner {
                total_count, depth, ..
            } => div()
                .mx(px(6.0))
                .my(px(4.0))
                .pl(px((depth as f32) * 10.0 + 8.0))
                .pr(px(8.0))
                .py(px(5.0))
                .rounded(px(5.0))
                .bg(palette.warning_bg)
                .text_size(gpui::rems(0.75))
                .text_color(palette.warning_fg)
                .child(format!(
                    "条目过多（共 {total_count} 项），请使用顶部过滤框查找"
                ))
                .into_any_element(),
            FlatTreeRow::DirError { message, depth, .. } => div()
                .pl(px((depth as f32) * 14.0 + 20.0))
                .pr(px(8.0))
                .py(px(3.0))
                .text_size(gpui::rems(0.75))
                .text_color(palette.danger_fg)
                .child(message)
                .into_any_element(),
        }
    }

    fn render_brain_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;

        let mut content = div()
            .id("brain-tree-scroll")
            .track_scroll(&self.brain_scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(4.0))
            .py(px(4.0))
            .flex()
            .flex_col()
            .gap(px(1.0));

        if !self.brain_section_expanded {
            // Collapsed section renders header only
            return div()
                .flex_shrink_0()
                .border_b_1()
                .border_color(palette.border)
                .child(self.render_section_header(
                    "brain-section-toggle",
                    self.brain_section_expanded,
                    "会话目录 (brain)".to_string(),
                    None,
                    cx.listener(|this, _, _, cx| {
                        this.brain_section_expanded = !this.brain_section_expanded;
                        cx.notify();
                    }),
                ));
        }

        if self.is_pending_session {
            content = content.child(
                div()
                    .mx(px(6.0))
                    .my(px(8.0))
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .bg(palette.surface_bg)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(gpui::rems(0.84))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.status_connecting)
                            .child("等待首轮对话生成会话 ID..."),
                    )
                    .child(
                        div()
                            .text_size(gpui::rems(0.75))
                            .text_color(palette.text_muted)
                            .child("在右侧终端发送首条消息后，将自动关联 brain 产物目录。"),
                    ),
            );
        } else if let Some(root) = &self.brain_root {
            if self.loading_dirs.contains(root) && !self.dir_cache.contains_key(root) {
                content = content.child(
                    div()
                        .px(px(10.0))
                        .py(px(10.0))
                        .text_size(gpui::rems(0.84))
                        .text_color(palette.text_muted)
                        .child("正在读取会话产物..."),
                );
            } else {
                let rows = flatten_tree_rows(
                    root,
                    &self.dir_cache,
                    &self.expanded_dirs,
                    &self.loading_dirs,
                    &self.dir_errors,
                    self.show_hidden_files,
                    &self.filter_query,
                    0,
                );
                if rows.is_empty() {
                    let msg = if !self.filter_query.trim().is_empty() {
                        "会话目录中无匹配文件"
                    } else {
                        "暂无会话产物（规划、报告等产物将自动显示在此）"
                    };
                    content = content.child(
                        div()
                            .px(px(10.0))
                            .py(px(10.0))
                            .text_size(gpui::rems(0.84))
                            .text_color(palette.text_muted)
                            .child(msg),
                    );
                } else {
                    for (idx, row) in rows.into_iter().enumerate() {
                        content = content.child(self.render_tree_row("brain-row", idx, row, cx));
                    }
                }
            }
        } else {
            content = content.child(
                div()
                    .px(px(10.0))
                    .py(px(10.0))
                    .text_size(gpui::rems(0.84))
                    .text_color(palette.text_muted)
                    .child("选择左侧会话以浏览产物目录"),
            );
        }

        let count_hint = self
            .brain_root
            .as_ref()
            .and_then(|r| self.dir_cache.get(r))
            .map(|l| format!("{}", l.total_count));

        div()
            .flex_1()
            .min_h(px(110.0))
            .max_h(px(280.0))
            .border_b_1()
            .border_color(palette.border)
            .flex()
            .flex_col()
            .child(self.render_section_header(
                "brain-section-toggle",
                self.brain_section_expanded,
                "会话目录 (brain)".to_string(),
                count_hint,
                cx.listener(|this, _, _, cx| {
                    this.brain_section_expanded = !this.brain_section_expanded;
                    cx.notify();
                }),
            ))
            .child(content)
    }

    fn render_project_pane(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let palette = self.palette;
        let is_local = !self.host_id.is_ssh();

        let header_title = if self.project_roots.len() == 1 {
            let name = basename(&self.project_roots[0]);
            format!("工程目录 ({name})")
        } else if self.project_roots.len() > 1 {
            format!("工程目录 ({} 个根)", self.project_roots.len())
        } else {
            "工程目录 (workspace)".to_string()
        };

        if !self.project_section_expanded {
            return div()
                .flex_shrink_0()
                .child(self.render_section_header(
                    "project-section-toggle",
                    self.project_section_expanded,
                    header_title,
                    None,
                    cx.listener(|this, _, _, cx| {
                        this.project_section_expanded = !this.project_section_expanded;
                        cx.notify();
                    }),
                ))
                .into_any_element();
        }

        let mut content = div()
            .id("project-tree-scroll")
            .track_scroll(&self.project_scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(4.0))
            .py(px(4.0))
            .flex()
            .flex_col()
            .gap(px(1.0));

        if self.project_roots.is_empty() {
            // Gentle unbound-directory card (NEVER forces a modal on browse click! GEMINI.md §6.1)
            let drop_hint = if is_local {
                "也可直接从 Finder 拖入文件夹到此区域"
            } else {
                "点击下方按钮输入远端工程目录路径"
            };
            content = content.child(
                div()
                    .mx(px(6.0))
                    .my(px(10.0))
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(palette.surface_bg)
                    .border_1()
                    .border_color(palette.border)
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(gpui::rems(0.92))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_primary)
                            .child("未关联工程目录"),
                    )
                    .child(
                        div()
                            .text_size(gpui::rems(0.84))
                            .text_color(palette.text_muted)
                            .child(drop_hint),
                    )
                    .child(
                        div()
                            .id("files-bind-project-btn")
                            .px(px(10.0))
                            .py(px(4.5))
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
                                    if let Some(cb) = &this.on_request_bind_dir {
                                        let cb = cb.clone();
                                        window.defer(cx, move |window, cx| cb(None, window, cx));
                                    }
                                }),
                            )
                            .child("选择目录"),
                    ),
            );
        } else if self.project_roots.len() == 1 {
            let root = &self.project_roots[0];
            if self.loading_dirs.contains(root) && !self.dir_cache.contains_key(root) {
                content = content.child(
                    div()
                        .px(px(10.0))
                        .py(px(10.0))
                        .text_size(gpui::rems(0.84))
                        .text_color(palette.text_muted)
                        .child("正在加载工程目录..."),
                );
            } else if let Some(err) = self.dir_errors.get(root) {
                content = content.child(
                    div()
                        .px(px(10.0))
                        .py(px(8.0))
                        .text_size(gpui::rems(0.84))
                        .text_color(palette.danger_fg)
                        .child(err.clone()),
                );
            } else {
                let rows = flatten_tree_rows(
                    root,
                    &self.dir_cache,
                    &self.expanded_dirs,
                    &self.loading_dirs,
                    &self.dir_errors,
                    self.show_hidden_files,
                    &self.filter_query,
                    0,
                );
                if rows.is_empty() {
                    let msg = if !self.filter_query.trim().is_empty() {
                        "工程目录中无匹配文件"
                    } else {
                        "目录为空"
                    };
                    content = content.child(
                        div()
                            .px(px(10.0))
                            .py(px(10.0))
                            .text_size(gpui::rems(0.84))
                            .text_color(palette.text_muted)
                            .child(msg),
                    );
                } else {
                    for (idx, row) in rows.into_iter().enumerate() {
                        content =
                            content.child(self.render_tree_row("project-row", idx, row, cx));
                    }
                }
            }
        } else {
            // Multiple roots: main project_dir + each `--add-dir` displayed side-by-side vertically
            let mut row_counter = 0usize;
            for (root_idx, root) in self.project_roots.iter().enumerate() {
                let is_expanded = self.expanded_dirs.contains(root);
                let root_clone = root.clone();
                let root_label = basename(root);
                let is_extra = root_idx > 0;

                content = content.child(
                    div()
                        .id(("project-multi-root", root_idx))
                        .px(px(6.0))
                        .py(px(4.5))
                        .mt(px(if root_idx == 0 { 0.0 } else { 4.0 }))
                        .rounded(px(4.0))
                        .bg(palette.surface_bg)
                        .hover(move |s| s.bg(palette.surface_hover_bg))
                        .cursor(CursorStyle::PointingHand)
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                this.toggle_dir(root_clone.clone(), window, cx);
                            }),
                        )
                        .child(
                            div()
                                .text_size(gpui::rems(0.75))
                                .text_color(palette.text_secondary)
                                .child(if is_expanded { "▾" } else { "▸" }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_size(gpui::rems(0.84))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text_primary)
                                .child(root_label),
                        )
                        .when(is_extra, |el| {
                            el.child(
                                div()
                                    .px(px(4.0))
                                    .rounded(px(3.0))
                                    .bg(palette.accent_soft_bg)
                                    .text_size(gpui::rems(0.75))
                                    .text_color(palette.accent)
                                    .child("add-dir"),
                            )
                        }),
                );

                if is_expanded {
                    let rows = flatten_tree_rows(
                        root,
                        &self.dir_cache,
                        &self.expanded_dirs,
                        &self.loading_dirs,
                        &self.dir_errors,
                        self.show_hidden_files,
                        &self.filter_query,
                        1,
                    );
                    for row in rows {
                        content = content.child(self.render_tree_row(
                            "project-multi-row",
                            row_counter,
                            row,
                            cx,
                        ));
                        row_counter += 1;
                    }
                }
            }
        }

        // Finder drag-and-drop directory binding for Local host (GEMINI.md §6.1)
        let mut pane = div()
            .id("project-pane-drop-zone")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.render_section_header(
                "project-section-toggle",
                self.project_section_expanded,
                header_title,
                None,
                cx.listener(|this, _, _, cx| {
                    this.project_section_expanded = !this.project_section_expanded;
                    cx.notify();
                }),
            ))
            .child(content);

        if is_local {
            pane = pane.on_drop(cx.listener(
                |this, dropped: &ExternalPaths, window, cx| {
                    if let Some(first_path) = dropped.paths().first() {
                        let target_dir = if first_path.is_dir() {
                            first_path.to_path_buf()
                        } else {
                            first_path
                                .parent()
                                .map(Path::to_path_buf)
                                .unwrap_or_else(|| first_path.to_path_buf())
                        };
                        let dir_str = target_dir.to_string_lossy().into_owned();
                        if !dir_str.is_empty() {
                            if let Some(cb) = &this.on_request_bind_dir {
                                let cb = cb.clone();
                                let dir = dir_str.clone();
                                window.defer(cx, move |window, cx| cb(Some(dir), window, cx));
                            }
                        }
                    }
                },
            ));
        }

        pane.into_any_element()
    }

    fn render_section_header(
        &self,
        id: &'static str,
        expanded: bool,
        title: String,
        badge: Option<String>,
        on_toggle: impl Fn(&gpui::MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        let palette = self.palette;
        div()
            .id(id)
            .h(px(32.0))
            .px(px(8.0))
            .bg(palette.sidebar_bg)
            .hover(move |s| s.bg(palette.surface_hover_bg))
            .border_b_1()
            .border_color(palette.border_subtle)
            .cursor(CursorStyle::PointingHand)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .on_mouse_down(MouseButton::Left, on_toggle)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .child(
                        div()
                            .text_size(gpui::rems(0.75))
                            .text_color(palette.text_muted)
                            .child(if expanded { "▾" } else { "▸" }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(gpui::rems(0.84))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text_secondary)
                            .child(title),
                    ),
            )
            .when(badge.is_some(), |el| {
                el.child(
                    div()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(8.0))
                        .bg(palette.surface_bg)
                        .text_size(gpui::rems(0.75))
                        .text_color(palette.text_muted)
                        .child(badge.unwrap_or_default()),
                )
            })
    }
}

impl Render for FilesSidebarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_filter_input(window, cx);
        let palette = self.palette;

        let header_title = self
            .browsing_session_title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("未选择会话");

        let filter_row = if let Some(input) = &self.filter_input {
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
            .bg(palette.sidebar_secondary_bg)
            .text_color(palette.text_primary)
            // Top context header & toolbar (GEMINI.md §6)
            .child(
                div()
                    .h(px(42.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(5.0))
                    .border_b_1()
                    .border_color(palette.border)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(gpui::rems(0.92))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_primary)
                            .child(header_title.to_string()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .flex_shrink_0()
                            .when(self.show_attach_button, |el| {
                                el.child(
                                    div()
                                        .id("files-attach-terminal-btn")
                                        .px(px(7.0))
                                        .py(px(3.0))
                                        .rounded(px(4.0))
                                        .bg(palette.accent)
                                        .hover(move |s| s.opacity(0.92))
                                        .cursor(CursorStyle::PointingHand)
                                        .text_size(gpui::rems(0.84))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.on_accent_fg())
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                this.emit_event(
                                                    WorkspaceEvent::AttachCurrentBrowsingSession,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        )
                                        .child("切入终端"),
                                )
                            })
                            .child(
                                div()
                                    .id("files-refresh-btn")
                                    .px(px(5.5))
                                    .py(px(3.0))
                                    .rounded(px(4.0))
                                    .bg(palette.surface_bg)
                                    .hover(move |s| s.bg(palette.surface_hover_bg))
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.84))
                                    .text_color(palette.text_secondary)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.emit_event(
                                                WorkspaceEvent::RefreshFiles,
                                                window,
                                                cx,
                                            );
                                        }),
                                    )
                                    .child("↻"),
                            )
                            .child(
                                div()
                                    .id("files-toggle-hidden-btn")
                                    .px(px(5.5))
                                    .py(px(3.0))
                                    .rounded(px(4.0))
                                    .bg(if self.show_hidden_files {
                                        palette.accent_soft_bg
                                    } else {
                                        palette.surface_bg
                                    })
                                    .border_1()
                                    .border_color(if self.show_hidden_files {
                                        palette.accent
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .hover(move |s| s.bg(palette.surface_hover_bg))
                                    .cursor(CursorStyle::PointingHand)
                                    .text_size(gpui::rems(0.84))
                                    .text_color(if self.show_hidden_files {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, window, cx| {
                                            this.show_hidden_files = !this.show_hidden_files;
                                            let next = this.show_hidden_files;
                                            if let Some(cb) = &this.on_toggle_hidden {
                                                cb(next, window, cx);
                                            }
                                            cx.notify();
                                        }),
                                    )
                                    .child(".*"),
                            ),
                    ),
            )
            // Live filename filter input
            .child(filter_row)
            // Upper pane: Session Artifacts (`brain/<id>`)
            .child(self.render_brain_pane(cx))
            // Lower pane: Project Workspace (`project_dir` + `--add-dir`)
            .child(self.render_project_pane(cx))
    }
}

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

/// Recursively flattens a cached directory tree into renderable rows, applying hidden-file
/// filtering, live filename query filtering, lazy-expansion placeholders, and large-dir truncation banners.
#[allow(clippy::too_many_arguments)]
pub fn flatten_tree_rows(
    root_dir: &str,
    cache: &HashMap<String, DirListing>,
    expanded_dirs: &HashSet<String>,
    loading_dirs: &HashSet<String>,
    dir_errors: &HashMap<String, String>,
    show_hidden_files: bool,
    filter_query: &str,
    start_depth: usize,
) -> Vec<FlatTreeRow> {
    let mut rows = Vec::new();
    let query = filter_query.trim().to_ascii_lowercase();
    flatten_dir_into(
        root_dir,
        cache,
        expanded_dirs,
        loading_dirs,
        dir_errors,
        show_hidden_files,
        &query,
        start_depth,
        &mut rows,
    );
    rows
}

#[allow(clippy::too_many_arguments)]
fn flatten_dir_into(
    dir_path: &str,
    cache: &HashMap<String, DirListing>,
    expanded_dirs: &HashSet<String>,
    loading_dirs: &HashSet<String>,
    dir_errors: &HashMap<String, String>,
    show_hidden_files: bool,
    query: &str,
    depth: usize,
    out: &mut Vec<FlatTreeRow>,
) {
    let Some(listing) = cache.get(dir_path) else {
        if loading_dirs.contains(dir_path) {
            out.push(FlatTreeRow::Loading {
                parent_path: dir_path.to_string(),
                depth,
            });
        } else if let Some(err) = dir_errors.get(dir_path) {
            out.push(FlatTreeRow::DirError {
                parent_path: dir_path.to_string(),
                message: err.clone(),
                depth,
            });
        }
        return;
    };

    for entry in &listing.entries {
        if !show_hidden_files && entry.is_hidden {
            continue;
        }

        let is_expanded = entry.is_dir && expanded_dirs.contains(&entry.path);
        let is_loading = entry.is_dir && loading_dirs.contains(&entry.path);

        if !query.is_empty() {
            let name_matches = entry.name.to_ascii_lowercase().contains(query);
            let mut child_rows = Vec::new();
            if entry.is_dir && cache.contains_key(&entry.path) {
                flatten_dir_into(
                    &entry.path,
                    cache,
                    expanded_dirs,
                    loading_dirs,
                    dir_errors,
                    show_hidden_files,
                    query,
                    depth + 1,
                    &mut child_rows,
                );
            }
            if !name_matches && child_rows.is_empty() {
                continue;
            }
            out.push(FlatTreeRow::Entry {
                entry: entry.clone(),
                depth,
                is_expanded: is_expanded || !child_rows.is_empty(),
                is_loading,
            });
            out.extend(child_rows);
        } else {
            out.push(FlatTreeRow::Entry {
                entry: entry.clone(),
                depth,
                is_expanded,
                is_loading,
            });
            if is_expanded {
                flatten_dir_into(
                    &entry.path,
                    cache,
                    expanded_dirs,
                    loading_dirs,
                    dir_errors,
                    show_hidden_files,
                    query,
                    depth + 1,
                    out,
                );
            }
        }
    }

    if listing.truncated {
        out.push(FlatTreeRow::TruncatedBanner {
            parent_path: dir_path.to_string(),
            total_count: listing.total_count,
            depth,
        });
    }
}

fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string()
}

fn file_badge(name: &str, palette: ThemePalette) -> (&'static str, Hsla) {
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("rs") => ("RS", palette.ansi[1]),
        Some("md" | "markdown") => ("MD", palette.accent),
        Some("toml" | "yaml" | "yml" | "json") => ("{}", palette.warning_fg),
        Some("ts" | "tsx") => ("TS", palette.ansi[4]),
        Some("js" | "jsx" | "mjs") => ("JS", palette.ansi[3]),
        Some("py") => ("PY", palette.ansi[2]),
        Some("go") => ("GO", palette.ansi[6]),
        Some("sh" | "zsh" | "bash") => ("$", palette.status_connected),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg") => ("IMG", palette.ansi[5]),
        Some("lock" | "log") => ("≡", palette.text_muted),
        _ => ("•", palette.text_muted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(name: &str, path: &str, is_dir: bool, is_hidden: bool, is_ignored: bool) -> DirEntry {
        DirEntry {
            name: name.to_string(),
            path: path.to_string(),
            is_dir,
            is_symlink: false,
            is_hidden,
            is_ignored,
            size_bytes: 0,
            modified_unix_secs: None,
        }
    }

    #[test]
    fn flatten_respects_hidden_ignored_expansion_and_truncation() {
        let mut cache = HashMap::new();
        cache.insert(
            "/proj".to_string(),
            DirListing {
                dir_path: "/proj".to_string(),
                entries: vec![
                    mk_entry(".git", "/proj/.git", true, true, true),
                    mk_entry("target", "/proj/target", true, false, true),
                    mk_entry("src", "/proj/src", true, false, false),
                    mk_entry("Cargo.toml", "/proj/Cargo.toml", false, false, false),
                ],
                total_count: 2500,
                truncated: true,
            },
        );
        cache.insert(
            "/proj/src".to_string(),
            DirListing {
                dir_path: "/proj/src".to_string(),
                entries: vec![mk_entry("main.rs", "/proj/src/main.rs", false, false, false)],
                total_count: 1,
                truncated: false,
            },
        );

        let mut expanded = HashSet::new();
        expanded.insert("/proj/src".to_string());
        let loading = HashSet::new();
        let errors = HashMap::new();

        // Hidden off: `.git` omitted, `src` expanded to `main.rs`, truncation banner appended
        let rows = flatten_tree_rows("/proj", &cache, &expanded, &loading, &errors, false, "", 0);
        assert_eq!(rows.len(), 5); // target, src, main.rs, Cargo.toml, TruncatedBanner
        assert!(matches!(
            rows.last(),
            Some(FlatTreeRow::TruncatedBanner { total_count: 2500, .. })
        ));

        // Filter query "main" keeps ancestor `src` and child `main.rs`
        let filtered =
            flatten_tree_rows("/proj", &cache, &HashSet::new(), &loading, &errors, false, "main", 0);
        assert_eq!(filtered.len(), 3); // src, main.rs, TruncatedBanner
    }
}
