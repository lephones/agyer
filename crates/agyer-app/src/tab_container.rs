use agyer_core::backend::{HostId, PtyHandle};
use agyer_core::config::TerminalConfig;
use agyer_core::fs_guard::FileKind;
use gpui::{
    anchored, deferred, div, px, AnyElement, AnyView, App, AppContext, Context, Entity, Focusable,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement, Pixels, Point,
    Render, StatefulInteractiveElement, Styled, Window,
};

use crate::app_types::{
    ClearTerminal, CloseActiveTab, FileTabState, FindInActiveView, FocusTab1, FocusTab2, FocusTab3,
    FocusTab4, FocusTab5, FocusTab6, FocusTab7, FocusTab8, FocusTab9, OpenFileCallback,
    OpenFileRequest, OpenUrlCallback, TabDescriptor, TabId, TabKind, TerminalId, WorkspaceEvent,
    WorkspaceEventCallback,
};
use crate::code_viewer::CodeViewerView;
use crate::image_viewer::ImageViewerView;
use crate::markdown_viewer::MarkdownViewerView;
use crate::terminal_view::TerminalView;
use crate::theme::ThemePalette;

struct TabSlot {
    descriptor: TabDescriptor,
    view: AnyView,
}

#[derive(Debug, Clone, Copy)]
struct TabContextMenuState {
    target_tab_id: TabId,
    position: Point<Pixels>,
}

/// Column 3: Tab bar + content area managing Tab 1 (unclosable primary `agy` terminal),
/// closable manual terminals, and deduplicated read-only file viewers (GEMINI.md §7.1).
pub struct TabContainerView {
    host_id: HostId,
    #[allow(dead_code)]
    terminal_config: TerminalConfig,
    tabs: Vec<TabSlot>,
    active_tab_id: TabId,
    primary_terminal: Entity<TerminalView>,
    palette: ThemePalette,
    on_event: Option<WorkspaceEventCallback>,
    context_menu: Option<TabContextMenuState>,
    #[allow(dead_code)]
    manual_terminal_counter: usize,
    pending_focus_terminal: Option<Entity<TerminalView>>,
}

impl TabContainerView {
    pub fn new(
        host_id: HostId,
        terminal_config: TerminalConfig,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Self {
        let primary_id = TabId::next();
        let term_id = TerminalId::next();
        let primary_terminal = cx.new(|cx| {
            TerminalView::new(
                term_id,
                true,
                host_id.clone(),
                terminal_config.clone(),
                palette,
                cx,
            )
        });
        let primary_slot = TabSlot {
            descriptor: TabDescriptor {
                id: primary_id,
                title: "agy · Terminal".to_string(),
                kind: TabKind::PrimaryAgyTerminal,
            },
            view: primary_terminal.clone().into(),
        };

        Self {
            host_id,
            terminal_config,
            tabs: vec![primary_slot],
            active_tab_id: primary_id,
            primary_terminal: primary_terminal.clone(),
            palette,
            on_event: None,
            context_menu: None,
            manual_terminal_counter: 0,
            pending_focus_terminal: Some(primary_terminal),
        }
    }

    pub fn set_on_event(&mut self, cb: WorkspaceEventCallback) {
        self.on_event = Some(cb);
    }

    pub fn set_host_id(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        self.host_id = host_id.clone();
        self.primary_terminal
            .update(cx, |term, cx| term.set_host_id(host_id, cx));
        cx.notify();
    }

    pub fn set_palette(&mut self, palette: ThemePalette, cx: &mut Context<Self>) {
        self.palette = palette;
        self.primary_terminal
            .update(cx, |term, cx| term.set_palette(palette, cx));

        for slot in self.tabs.iter().skip(1) {
            propagate_palette_to_view(&slot.view, palette, cx);
        }
        cx.notify();
    }

    /// Updates monospace font configuration across Tab 1, all manual terminals, and all open
    /// code/Markdown viewer tabs.
    pub fn set_font_config(
        &mut self,
        font_family: &str,
        font_size: f32,
        line_height: f32,
        cx: &mut Context<Self>,
    ) {
        let (clamped_size, clamped_line_height) = clamp_font_config(font_size, line_height);
        self.terminal_config.font_family = font_family.to_string();
        self.terminal_config.font_size = clamped_size;
        self.terminal_config.line_height = clamped_line_height;

        self.primary_terminal.update(cx, |term, cx| {
            term.set_font_config(font_family, clamped_size, clamped_line_height, cx);
        });

        for slot in self.tabs.iter().skip(1) {
            propagate_font_config_to_view(
                &slot.view,
                font_family,
                clamped_size,
                clamped_line_height,
                cx,
            );
        }
        cx.notify();
    }

    pub fn primary_terminal(&self) -> &Entity<TerminalView> {
        &self.primary_terminal
    }

    pub fn set_primary_title(&mut self, title: impl Into<String>, cx: &mut Context<Self>) {
        if let Some(first) = self.tabs.first_mut() {
            first.descriptor.title = title.into();
            cx.notify();
        }
    }

    pub fn active_tab_id(&self) -> TabId {
        self.active_tab_id
    }

    #[allow(dead_code)]
    pub fn active_descriptor(&self) -> Option<&TabDescriptor> {
        self.tabs
            .iter()
            .find(|t| t.descriptor.id == self.active_tab_id)
            .map(|t| &t.descriptor)
    }

    #[allow(dead_code)]
    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub fn descriptors(&self) -> Vec<TabDescriptor> {
        self.tabs.iter().map(|t| t.descriptor.clone()).collect()
    }

    pub fn active_view(&self) -> Option<AnyView> {
        self.tabs
            .iter()
            .find(|t| t.descriptor.id == self.active_tab_id)
            .map(|t| t.view.clone())
    }

    #[allow(dead_code)]
    pub fn view_for_tab(&self, id: TabId) -> Option<AnyView> {
        self.tabs
            .iter()
            .find(|t| t.descriptor.id == id)
            .map(|t| t.view.clone())
    }

    /// Returns the active `TerminalView` if the active tab is Tab 1 or a Manual Terminal.
    pub fn active_terminal(&self) -> Option<Entity<TerminalView>> {
        let slot = self
            .tabs
            .iter()
            .find(|t| t.descriptor.id == self.active_tab_id)?;
        match slot.descriptor.kind {
            TabKind::PrimaryAgyTerminal => Some(self.primary_terminal.clone()),
            TabKind::ManualTerminal(_) => slot.view.clone().downcast::<TerminalView>().ok(),
            TabKind::FileViewer(_) => None,
        }
    }

    /// Activates tab by 1-based shortcut index (`Cmd+1` .. `Cmd+9`) and queues terminal focus.
    pub fn activate_index(&mut self, one_based_index: usize, cx: &mut Context<Self>) {
        let ids: Vec<TabId> = self.tabs.iter().map(|t| t.descriptor.id).collect();
        if let Some(target_id) = resolve_one_based_tab_id(&ids, one_based_index) {
            self.activate_tab(target_id, cx);
        }
    }

    /// Activates tab by 1-based index and immediately focuses it if it is a terminal.
    pub fn activate_index_and_focus(
        &mut self,
        one_based_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_index(one_based_index, cx);
        self.focus_active_terminal(window, cx);
    }

    pub fn activate_tab(&mut self, id: TabId, cx: &mut Context<Self>) {
        if let Some(slot) = self.tabs.iter().find(|t| t.descriptor.id == id) {
            self.active_tab_id = id;
            self.context_menu = None;
            self.pending_focus_terminal = match slot.descriptor.kind {
                TabKind::PrimaryAgyTerminal => Some(self.primary_terminal.clone()),
                TabKind::ManualTerminal(_) => slot.view.clone().downcast::<TerminalView>().ok(),
                TabKind::FileViewer(_) => None,
            };
            cx.notify();
        }
    }

    pub fn activate_tab_and_focus(
        &mut self,
        id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_tab(id, cx);
        self.focus_active_terminal(window, cx);
    }

    pub fn focus_active_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(term) = self.active_terminal() {
            self.pending_focus_terminal = None;
            let focus = term.read(cx).focus_handle(cx);
            window.focus(&focus);
        }
    }

    /// Finds an already-open file viewer tab by exact path (for deduplication per GEMINI.md §6.3).
    pub fn find_file_tab(&self, path: &str) -> Option<TabId> {
        let descriptors: Vec<&TabDescriptor> = self.tabs.iter().map(|t| &t.descriptor).collect();
        find_file_tab_in_descriptors(&descriptors, path)
    }

    /// Appends a new closable tab (manual terminal or file viewer) and activates it.
    pub fn push_tab(&mut self, descriptor: TabDescriptor, view: AnyView, cx: &mut Context<Self>) {
        let id = descriptor.id;
        let maybe_term = match descriptor.kind {
            TabKind::ManualTerminal(_) => view.clone().downcast::<TerminalView>().ok(),
            _ => None,
        };
        self.tabs.push(TabSlot { descriptor, view });
        self.active_tab_id = id;
        self.context_menu = None;
        self.pending_focus_terminal = maybe_term;
        cx.notify();
    }

    /// Creates, configures, appends, and activates a new independent closable manual terminal tab.
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn open_manual_terminal(
        &mut self,
        title: Option<String>,
        cwd_hint: Option<String>,
        home_dir_hint: Option<String>,
        pty: Option<PtyHandle>,
        on_open_file: Option<OpenFileCallback>,
        on_open_url: Option<OpenUrlCallback>,
        cx: &mut Context<Self>,
    ) -> (TabId, Entity<TerminalView>) {
        self.manual_terminal_counter += 1;
        let tab_id = TabId::next();
        let term_id = TerminalId::next();
        let tab_title = title.unwrap_or_else(|| {
            if self.host_id.is_ssh() {
                format!("ssh #{}", self.manual_terminal_counter)
            } else {
                format!("shell #{}", self.manual_terminal_counter)
            }
        });

        let host_id = self.host_id.clone();
        let config = self.terminal_config.clone();
        let palette = self.palette;

        let terminal = cx.new(|cx| {
            let mut view = TerminalView::new(term_id, false, host_id, config, palette, cx);
            view.set_cwd_hint(cwd_hint);
            if let Some(home) = home_dir_hint {
                view.set_home_dir_hint(Some(home));
            }
            if let Some(cb) = on_open_file {
                view.set_on_open_file(cb);
            }
            if let Some(cb) = on_open_url {
                view.set_on_open_url(cb);
            }
            if let Some(handle) = pty {
                view.attach_pty(handle, cx);
            }
            view
        });

        let descriptor = TabDescriptor {
            id: tab_id,
            title: tab_title,
            kind: TabKind::ManualTerminal(term_id),
        };
        self.push_tab(descriptor, terminal.clone().into(), cx);
        (tab_id, terminal)
    }

    /// Closes a tab if and only if it is closable (NEVER closes Tab 1 / index 0).
    /// Cleanly kills the underlying PTY if the closed tab is a manual terminal.
    pub fn close_tab(&mut self, id: TabId, cx: &mut Context<Self>) -> bool {
        self.context_menu = None;
        let Some(pos) = self.tabs.iter().position(|t| t.descriptor.id == id) else {
            return false;
        };
        if pos == 0 || !self.tabs[pos].descriptor.is_closable() {
            return false;
        }
        let removed = self.tabs.remove(pos);
        if matches!(removed.descriptor.kind, TabKind::ManualTerminal(_)) {
            if let Ok(term) = removed.view.downcast::<TerminalView>() {
                term.update(cx, |t, _| t.kill_pty());
            }
        }
        if self.active_tab_id == id {
            let fallback = pos.saturating_sub(1);
            if let Some(slot) = self.tabs.get(fallback) {
                self.active_tab_id = slot.descriptor.id;
                self.pending_focus_terminal = match slot.descriptor.kind {
                    TabKind::PrimaryAgyTerminal => Some(self.primary_terminal.clone()),
                    TabKind::ManualTerminal(_) => {
                        slot.view.clone().downcast::<TerminalView>().ok()
                    }
                    TabKind::FileViewer(_) => None,
                };
            }
        }
        cx.notify();
        true
    }

    /// Closes the currently active tab unless it is Tab 1 (GEMINI.md §7.1 & §9.3).
    pub fn close_active_tab(&mut self, cx: &mut Context<Self>) -> bool {
        self.close_tab(self.active_tab_id, cx)
    }

    /// Closes all read-only file tabs while ALWAYS preserving Tab 1 and all manual terminals
    /// (GEMINI.md §7.1).
    pub fn close_all_file_tabs(&mut self, cx: &mut Context<Self>) {
        self.remove_file_tabs(cx);
    }

    /// Removes all file viewer tabs (returning how many were removed), preserving Tab 1 and
    /// every manual terminal tab.
    pub fn remove_file_tabs(&mut self, cx: &mut Context<Self>) -> usize {
        self.context_menu = None;
        let before = self.tabs.len();
        self.tabs
            .retain(|t| !t.descriptor.is_file_viewer() || !t.descriptor.is_closable());
        let removed = before.saturating_sub(self.tabs.len());
        self.ensure_active_tab_valid();
        cx.notify();
        removed
    }

    /// Closes all file viewer tabs OTHER than `keep_id`, while ALWAYS preserving Tab 1 and all
    /// manual terminals (GEMINI.md §7.1).
    pub fn close_other_file_tabs(&mut self, keep_id: TabId, cx: &mut Context<Self>) -> usize {
        self.context_menu = None;
        let before = self.tabs.len();
        self.tabs.retain(|t| {
            !t.descriptor.is_file_viewer()
                || !t.descriptor.is_closable()
                || t.descriptor.id == keep_id
        });
        let removed = before.saturating_sub(self.tabs.len());
        if !self.tabs.iter().any(|t| t.descriptor.id == self.active_tab_id) {
            if self.tabs.iter().any(|t| t.descriptor.id == keep_id) {
                self.active_tab_id = keep_id;
            } else {
                self.ensure_active_tab_valid();
            }
        }
        cx.notify();
        removed
    }

    /// Terminates and removes all manual terminal tabs while keeping Tab 1 intact.
    pub fn kill_all_manual_terminals(&mut self, cx: &mut Context<Self>) {
        self.context_menu = None;
        let mut kept = Vec::with_capacity(self.tabs.len());
        for (idx, slot) in self.tabs.drain(..).enumerate() {
            if idx > 0 && matches!(slot.descriptor.kind, TabKind::ManualTerminal(_)) {
                if let Ok(term) = slot.view.downcast::<TerminalView>() {
                    term.update(cx, |t, _| t.kill_pty());
                }
            } else {
                kept.push(slot);
            }
        }
        self.tabs = kept;
        self.ensure_active_tab_valid();
        cx.notify();
    }

    /// Kills Tab 1's PTY and kills + removes all manual terminal tabs (used on host switch / exit).
    pub fn kill_all_terminals(&mut self, cx: &mut Context<Self>) {
        self.primary_terminal.update(cx, |t, _| t.kill_pty());
        self.kill_all_manual_terminals(cx);
    }

    /// Returns whether any manual terminal tabs exist (used by Host-switch guard).
    pub fn has_manual_terminals(&self) -> bool {
        self.tabs
            .iter()
            .any(|t| matches!(t.descriptor.kind, TabKind::ManualTerminal(_)))
    }

    /// Returns true if Tab 1 has an active foreground process OR any manual terminal tab exists
    /// (Host-switch guard per GEMINI.md §3.3).
    pub fn has_any_active_terminal_work(&self, cx: &App) -> bool {
        self.primary_terminal.read(cx).has_foreground_process() || self.has_manual_terminals()
    }

    /// Routes `Cmd+F` to the active terminal, code viewer, or Markdown viewer.
    pub fn find_in_active_tab(&mut self, cx: &mut Context<Self>) {
        if let Some(term) = self.active_terminal() {
            term.update(cx, |t, cx| t.open_search(cx));
            return;
        }
        if let Some(view) = self.active_view() {
            if let Ok(code_view) = view.clone().downcast::<CodeViewerView>() {
                code_view.update(cx, |v, cx| v.toggle_search(cx));
            } else if let Ok(md_view) = view.downcast::<MarkdownViewerView>() {
                md_view.update(cx, |v, cx| v.toggle_search(cx));
            }
        }
    }

    /// Routes `Cmd+K` clear-screen to the active terminal (Tab 1 or manual terminal).
    pub fn clear_active_terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(term) = self.active_terminal() {
            term.update(cx, |t, cx| t.clear_screen(cx));
        }
    }

    /// Builds a closable `TabDescriptor` for a read-only file viewer tab from an `OpenFileRequest`
    /// and `FileTabState`.
    pub fn make_file_descriptor(req: &OpenFileRequest, state: FileTabState) -> TabDescriptor {
        let title = if state.display_name.is_empty() {
            req.path.clone()
        } else {
            state.display_name.clone()
        };
        TabDescriptor {
            id: TabId::next(),
            title,
            kind: TabKind::FileViewer(state),
        }
    }

    fn ensure_active_tab_valid(&mut self) {
        if !self.tabs.iter().any(|t| t.descriptor.id == self.active_tab_id) {
            if let Some(first) = self.tabs.first() {
                self.active_tab_id = first.descriptor.id;
                if matches!(first.descriptor.kind, TabKind::PrimaryAgyTerminal) {
                    self.pending_focus_terminal = Some(self.primary_terminal.clone());
                }
            }
        }
    }

    fn emit_event(&self, event: WorkspaceEvent, window: &mut Window, cx: &mut App) {
        if let Some(cb) = &self.on_event {
            let cb = cb.clone();
            // Defer so the emitting tab container's entity is returned to the app before
            // the workspace handler mutates it again (avoids gpui double-lease panic).
            window.defer(cx, move |window, cx| cb(event, window, cx));
        }
    }

    fn render_context_menu(
        &self,
        menu: TabContextMenuState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let target_id = menu.target_tab_id;
        let is_target_closable = self
            .tabs
            .iter()
            .position(|t| t.descriptor.id == target_id)
            .map(|idx| idx > 0 && self.tabs[idx].descriptor.is_closable())
            .unwrap_or(false);

        let other_file_tabs_exist = self
            .tabs
            .iter()
            .any(|t| t.descriptor.is_file_viewer() && t.descriptor.id != target_id);
        let any_file_tabs_exist = self.tabs.iter().any(|t| t.descriptor.is_file_viewer());

        let menu_panel = div()
            .id("tab-context-menu")
            .w(px(184.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .bg(self.palette.surface_bg)
            .border_1()
            .border_color(self.palette.border)
            .shadow_md()
            .flex()
            .flex_col()
            .on_mouse_down_out(cx.listener(|this, _ev: &MouseDownEvent, _window, cx| {
                this.context_menu = None;
                cx.notify();
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(self.render_menu_item(
                "tab-ctx-close-current",
                "关闭当前 Tab",
                is_target_closable,
                cx.listener(move |this, _ev: &MouseDownEvent, window, cx| {
                    if is_target_closable {
                        this.close_tab(target_id, cx);
                        this.emit_event(WorkspaceEvent::CloseTab(target_id), window, cx);
                    }
                    this.context_menu = None;
                    cx.stop_propagation();
                    cx.notify();
                }),
            ))
            .child(
                div()
                    .h(px(1.0))
                    .my(px(3.0))
                    .mx(px(6.0))
                    .bg(self.palette.border_subtle),
            )
            .child(self.render_menu_item(
                "tab-ctx-close-other-files",
                "关闭其他文件 Tab",
                other_file_tabs_exist,
                cx.listener(move |this, _ev: &MouseDownEvent, window, cx| {
                    if other_file_tabs_exist {
                        this.close_other_file_tabs(target_id, cx);
                        this.emit_event(
                            WorkspaceEvent::CloseOtherFileTabs(target_id),
                            window,
                            cx,
                        );
                    }
                    this.context_menu = None;
                    cx.stop_propagation();
                    cx.notify();
                }),
            ))
            .child(self.render_menu_item(
                "tab-ctx-close-all-files",
                "关闭所有文件 Tab",
                any_file_tabs_exist,
                cx.listener(move |this, _ev: &MouseDownEvent, window, cx| {
                    if any_file_tabs_exist {
                        this.close_all_file_tabs(cx);
                        this.emit_event(WorkspaceEvent::CloseAllFileTabs, window, cx);
                    }
                    this.context_menu = None;
                    cx.stop_propagation();
                    cx.notify();
                }),
            ));

        deferred(
            anchored()
                .position(menu.position)
                .snap_to_window_with_margin(px(8.0))
                .child(menu_panel),
        )
        .with_priority(10)
        .into_any_element()
    }

    fn render_menu_item(
        &self,
        id: &'static str,
        label: &'static str,
        enabled: bool,
        on_click: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let mut item = div()
            .id(id)
            .mx(px(4.0))
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(4.0))
            .text_xs()
            .text_color(if enabled {
                self.palette.text_primary
            } else {
                self.palette.text_muted
            })
            .child(label);

        if enabled {
            item = item
                .cursor_pointer()
                .hover(|s| s.bg(self.palette.surface_hover_bg))
                .on_mouse_down(MouseButton::Left, on_click);
        }

        item.into_any_element()
    }
}

impl Render for TabContainerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Apply any queued focus transition when switching to Tab 1 or a manual terminal.
        if let Some(term) = self.pending_focus_terminal.take() {
            let focus = term.read(cx).focus_handle(cx);
            window.focus(&focus);
        }

        let active_view = self
            .tabs
            .iter()
            .find(|t| t.descriptor.id == self.active_tab_id)
            .or_else(|| self.tabs.first())
            .map(|t| t.view.clone());

        let mut tabs_strip = div()
            .id("tab-bar-scroll-strip")
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .gap(px(4.0))
            .overflow_x_scroll();

        for (idx, slot) in self.tabs.iter().enumerate() {
            let tab_id = slot.descriptor.id;
            let is_active = tab_id == self.active_tab_id;
            let is_primary = idx == 0 || !slot.descriptor.is_closable();
            let (badge_text, badge_color) = tab_badge(&slot.descriptor.kind, &self.palette);
            let title = truncate_tab_title(&slot.descriptor.title, 28);

            let mut tab_el = div()
                .id(("agyer-tab", tab_id.0))
                .flex_shrink_0()
                .h(px(31.0))
                .px(px(9.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(px(5.0))
                .bg(if is_active {
                    self.palette.surface_active_bg
                } else {
                    self.palette.surface_bg
                })
                .border_1()
                .border_color(if is_active {
                    self.palette.accent
                } else {
                    self.palette.border_subtle
                })
                .hover(|s| {
                    if is_active {
                        s
                    } else {
                        s.bg(self.palette.surface_hover_bg)
                    }
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _ev: &MouseDownEvent, window, cx| {
                        this.activate_tab_and_focus(tab_id, window, cx);
                        this.emit_event(WorkspaceEvent::ActivateTab(tab_id), window, cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev: &MouseDownEvent, _window, cx| {
                        this.context_menu = Some(TabContextMenuState {
                            target_tab_id: tab_id,
                            position: ev.position,
                        });
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(badge_color)
                        .child(badge_text),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if is_active {
                            self.palette.text_primary
                        } else {
                            self.palette.text_secondary
                        })
                        .child(title),
                );

            // Tab 1 NEVER has a close button; all manual terminals & file tabs get an explicit `×`.
            if !is_primary {
                tab_el = tab_el.child(
                    div()
                        .id(("agyer-tab-close", tab_id.0))
                        .ml(px(2.0))
                        .px(px(3.0))
                        .rounded(px(3.0))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(self.palette.text_muted)
                        .hover(|s| {
                            s.bg(self.palette.surface_hover_bg)
                                .text_color(self.palette.text_primary)
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                if this.close_tab(tab_id, cx) {
                                    this.emit_event(WorkspaceEvent::CloseTab(tab_id), window, cx);
                                }
                            }),
                        )
                        .child("×"),
                );
            }

            tabs_strip = tabs_strip.child(tab_el);
        }

        // `+` button pinned on the right edge of the tab bar for opening a new manual terminal.
        let add_btn = div()
            .id("tab-bar-new-manual-terminal")
            .flex_shrink_0()
            .w(px(26.0))
            .h(px(30.0))
            .rounded(px(5.0))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .bg(self.palette.surface_bg)
            .border_1()
            .border_color(self.palette.border_subtle)
            .hover(|s| {
                s.bg(self.palette.surface_hover_bg)
                    .text_color(self.palette.text_primary)
            })
            .text_sm()
            .text_color(self.palette.text_secondary)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseDownEvent, window, cx| {
                    this.context_menu = None;
                    this.emit_event(WorkspaceEvent::NewManualTerminal, window, cx);
                }),
            )
            .child("+");

        let tab_bar = div()
            .h(px(42.0))
            .w_full()
            .flex_shrink_0()
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .bg(self.palette.sidebar_bg)
            .border_b_1()
            .border_color(self.palette.border)
            .child(tabs_strip)
            .child(add_btn);

        let mut root = div()
            .id("agyer-tab-container-root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(self.palette.window_bg)
            .on_action(cx.listener(|this, _: &FocusTab1, window, cx| {
                this.activate_index_and_focus(1, window, cx);
                let id = this.active_tab_id();
                this.emit_event(WorkspaceEvent::ActivateTab(id), window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTab2, window, cx| {
                this.activate_index_and_focus(2, window, cx);
                let id = this.active_tab_id();
                this.emit_event(WorkspaceEvent::ActivateTab(id), window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTab3, window, cx| {
                this.activate_index_and_focus(3, window, cx);
                let id = this.active_tab_id();
                this.emit_event(WorkspaceEvent::ActivateTab(id), window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTab4, window, cx| {
                this.activate_index_and_focus(4, window, cx);
                let id = this.active_tab_id();
                this.emit_event(WorkspaceEvent::ActivateTab(id), window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTab5, window, cx| {
                this.activate_index_and_focus(5, window, cx);
                let id = this.active_tab_id();
                this.emit_event(WorkspaceEvent::ActivateTab(id), window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTab6, window, cx| {
                this.activate_index_and_focus(6, window, cx);
                let id = this.active_tab_id();
                this.emit_event(WorkspaceEvent::ActivateTab(id), window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTab7, window, cx| {
                this.activate_index_and_focus(7, window, cx);
                let id = this.active_tab_id();
                this.emit_event(WorkspaceEvent::ActivateTab(id), window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTab8, window, cx| {
                this.activate_index_and_focus(8, window, cx);
                let id = this.active_tab_id();
                this.emit_event(WorkspaceEvent::ActivateTab(id), window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusTab9, window, cx| {
                this.activate_index_and_focus(9, window, cx);
                let id = this.active_tab_id();
                this.emit_event(WorkspaceEvent::ActivateTab(id), window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseActiveTab, window, cx| {
                let target = this.active_tab_id;
                if this.close_active_tab(cx) {
                    this.emit_event(WorkspaceEvent::CloseTab(target), window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FindInActiveView, _window, cx| {
                this.find_in_active_tab(cx);
            }))
            .on_action(cx.listener(|this, _: &ClearTerminal, _window, cx| {
                this.clear_active_terminal(cx);
            }))
            .child(tab_bar);

        if let Some(view) = active_view {
            root = root.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(view),
            );
        }

        if let Some(menu) = self.context_menu {
            root = root.child(self.render_context_menu(menu, cx));
        }

        root
    }
}

fn propagate_palette_to_view(view: &AnyView, palette: ThemePalette, cx: &mut App) {
    let view = match view.clone().downcast::<TerminalView>() {
        Ok(term) => {
            term.update(cx, |v, cx| v.set_palette(palette, cx));
            return;
        }
        Err(v) => v,
    };
    let view = match view.downcast::<CodeViewerView>() {
        Ok(code) => {
            code.update(cx, |v, cx| v.set_palette(palette, cx));
            return;
        }
        Err(v) => v,
    };
    let view = match view.downcast::<MarkdownViewerView>() {
        Ok(md) => {
            md.update(cx, |v, cx| v.set_palette(palette, cx));
            return;
        }
        Err(v) => v,
    };
    if let Ok(img) = view.downcast::<ImageViewerView>() {
        img.update(cx, |v, cx| v.set_palette(palette, cx));
    }
}

fn propagate_font_config_to_view(
    view: &AnyView,
    font_family: &str,
    font_size: f32,
    line_height: f32,
    cx: &mut App,
) {
    let view = match view.clone().downcast::<TerminalView>() {
        Ok(term) => {
            term.update(cx, |v, cx| {
                v.set_font_config(font_family, font_size, line_height, cx);
            });
            return;
        }
        Err(v) => v,
    };
    let view = match view.downcast::<CodeViewerView>() {
        Ok(code) => {
            code.update(cx, |v, cx| {
                v.set_font_config(font_family, font_size, line_height, cx);
            });
            return;
        }
        Err(v) => v,
    };
    if let Ok(md) = view.downcast::<MarkdownViewerView>() {
        md.update(cx, |v, cx| {
            v.set_font_config(font_family, font_size, line_height, cx);
        });
    }
}

fn tab_badge(kind: &TabKind, palette: &ThemePalette) -> (&'static str, gpui::Hsla) {
    match kind {
        TabKind::PrimaryAgyTerminal => (">_", palette.status_connected),
        TabKind::ManualTerminal(_) => (">_", palette.accent),
        TabKind::FileViewer(file) => match file.kind {
            FileKind::Markdown => ("MD", palette.accent),
            FileKind::Image => ("IMG", palette.ansi[5]),
            FileKind::Binary => ("BIN", palette.warning_fg),
            FileKind::Directory => ("DIR", palette.text_muted),
            FileKind::Text => {
                let badge = file_ext_badge(&file.display_name);
                let color = if badge == "HTML" {
                    palette.accent
                } else {
                    palette.text_muted
                };
                (badge, color)
            }
        },
    }
}

fn file_ext_badge(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "rs" => "RS",
        "ts" | "tsx" => "TS",
        "js" | "jsx" => "JS",
        "py" => "PY",
        "go" => "GO",
        "json" => "{}",
        "toml" | "yaml" | "yml" => "CFG",
        "sh" | "zsh" | "bash" => "SH",
        "sql" => "SQL",
        "html" | "htm" => "HTML",
        "xml" | "svg" => "<>",
        "css" | "scss" => "CSS",
        "log" | "txt" => "TXT",
        _ => "DOC",
    }
}

fn truncate_tab_title(title: &str, max_chars: usize) -> String {
    let count = title.chars().count();
    if count <= max_chars {
        return title.to_string();
    }
    let prefix: String = title.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

// ============================================================================
// Pure Tab Invariant Helpers (shared by TabContainerView & Unit Tests)
// ============================================================================

fn clamp_font_config(font_size: f32, line_height: f32) -> (f32, f32) {
    (font_size.clamp(10.0, 24.0), line_height.clamp(1.0, 2.5))
}

fn resolve_one_based_tab_id(ids: &[TabId], one_based_index: usize) -> Option<TabId> {
    one_based_index
        .checked_sub(1)
        .and_then(|idx| ids.get(idx))
        .copied()
}

fn find_file_tab_in_descriptors(descriptors: &[&TabDescriptor], path: &str) -> Option<TabId> {
    descriptors
        .iter()
        .find(|d| d.file_path() == Some(path))
        .map(|d| d.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pure descriptor-level mirror of `TabContainerView`'s tab-strip invariants so unit tests
    /// verify every contract deterministically without requiring a macOS GUI window server.
    struct TabListModel {
        tabs: Vec<TabDescriptor>,
        active_tab_id: TabId,
    }

    impl TabListModel {
        fn new() -> Self {
            let primary_id = TabId::next();
            Self {
                tabs: vec![TabDescriptor {
                    id: primary_id,
                    title: "agy · Terminal".to_string(),
                    kind: TabKind::PrimaryAgyTerminal,
                }],
                active_tab_id: primary_id,
            }
        }

        fn push_manual(&mut self, title: &str) -> TabId {
            let id = TabId::next();
            self.tabs.push(TabDescriptor {
                id,
                title: title.to_string(),
                kind: TabKind::ManualTerminal(TerminalId::next()),
            });
            self.active_tab_id = id;
            id
        }

        fn push_file(&mut self, path: &str, kind: FileKind) -> TabId {
            if let Some(existing) = self.find_file(path) {
                self.active_tab_id = existing;
                return existing;
            }
            let req = OpenFileRequest::new(path);
            let state = FileTabState::from_request(&req, kind);
            let desc = TabContainerView::make_file_descriptor(&req, state);
            let id = desc.id;
            self.tabs.push(desc);
            self.active_tab_id = id;
            id
        }

        fn find_file(&self, path: &str) -> Option<TabId> {
            let refs: Vec<&TabDescriptor> = self.tabs.iter().collect();
            find_file_tab_in_descriptors(&refs, path)
        }

        fn close_tab(&mut self, id: TabId) -> bool {
            let Some(pos) = self.tabs.iter().position(|t| t.id == id) else {
                return false;
            };
            if pos == 0 || !self.tabs[pos].is_closable() {
                return false;
            }
            self.tabs.remove(pos);
            if self.active_tab_id == id {
                let fallback = pos.saturating_sub(1);
                if let Some(slot) = self.tabs.get(fallback) {
                    self.active_tab_id = slot.id;
                }
            }
            true
        }

        fn close_active(&mut self) -> bool {
            self.close_tab(self.active_tab_id)
        }

        fn close_all_file_tabs(&mut self) {
            self.tabs
                .retain(|t| !t.is_file_viewer() || !t.is_closable());
            if !self.tabs.iter().any(|t| t.id == self.active_tab_id) {
                self.active_tab_id = self.tabs[0].id;
            }
        }

        fn close_other_file_tabs(&mut self, keep_id: TabId) {
            self.tabs
                .retain(|t| !t.is_file_viewer() || !t.is_closable() || t.id == keep_id);
            if !self.tabs.iter().any(|t| t.id == self.active_tab_id) {
                if self.tabs.iter().any(|t| t.id == keep_id) {
                    self.active_tab_id = keep_id;
                } else {
                    self.active_tab_id = self.tabs[0].id;
                }
            }
        }
    }

    #[test]
    fn tab1_primary_terminal_is_permanently_unclosable() {
        let mut model = TabListModel::new();
        let primary_id = model.tabs[0].id;

        assert!(!model.tabs[0].is_closable());
        assert!(!model.close_tab(primary_id));
        assert!(!model.close_active());
        assert_eq!(model.tabs.len(), 1);
        assert_eq!(model.active_tab_id, primary_id);

        let f1 = model.push_file("/repo/README.md", FileKind::Markdown);
        model.close_other_file_tabs(f1);
        assert_eq!(model.tabs[0].id, primary_id);
        model.close_all_file_tabs();
        assert_eq!(model.tabs.len(), 1);
        assert_eq!(model.tabs[0].id, primary_id);
    }

    #[test]
    fn file_tab_deduplication_reuses_existing_tab() {
        let mut model = TabListModel::new();
        let id1 = model.push_file("/repo/src/main.rs", FileKind::Text);
        let id2 = model.push_file("/repo/plan.md", FileKind::Markdown);
        let id1_again = model.push_file("/repo/src/main.rs", FileKind::Text);

        assert_eq!(id1, id1_again);
        assert_ne!(id1, id2);
        assert_eq!(model.tabs.len(), 3); // Tab 1 + 2 unique file tabs
        assert_eq!(model.active_tab_id, id1);
        assert_eq!(model.find_file("/repo/src/main.rs"), Some(id1));
        assert_eq!(model.find_file("/repo/missing.rs"), None);
    }

    #[test]
    fn close_all_file_tabs_preserves_tab1_and_all_manual_terminals() {
        let mut model = TabListModel::new();
        let primary = model.tabs[0].id;
        let m1 = model.push_manual("shell #1");
        let _f1 = model.push_file("/repo/a.rs", FileKind::Text);
        let m2 = model.push_manual("shell #2");
        let f2 = model.push_file("/repo/b.md", FileKind::Markdown);
        assert_eq!(model.active_tab_id, f2);

        model.close_all_file_tabs();

        let remaining: Vec<TabId> = model.tabs.iter().map(|t| t.id).collect();
        assert_eq!(remaining, vec![primary, m1, m2]);
        assert_eq!(model.active_tab_id, primary);
    }

    #[test]
    fn close_other_file_tabs_keeps_target_file_tab_and_all_terminals() {
        let mut model = TabListModel::new();
        let primary = model.tabs[0].id;
        let m1 = model.push_manual("shell #1");
        let f1 = model.push_file("/repo/a.rs", FileKind::Text);
        let f2 = model.push_file("/repo/b.rs", FileKind::Text);
        let f3 = model.push_file("/repo/c.md", FileKind::Markdown);

        model.close_other_file_tabs(f2);

        let remaining: Vec<TabId> = model.tabs.iter().map(|t| t.id).collect();
        assert_eq!(remaining, vec![primary, m1, f2]);
        assert_eq!(model.active_tab_id, f2);
        assert!(model.find_file("/repo/a.rs").is_none());
        assert!(model.find_file("/repo/c.md").is_none());
        assert_ne!(f1, f3);
    }

    #[test]
    fn one_based_index_resolution_and_close_fallback() {
        let mut model = TabListModel::new();
        let primary = model.tabs[0].id;
        let m1 = model.push_manual("shell #1");
        let f1 = model.push_file("/repo/Cargo.toml", FileKind::Text);

        let ids: Vec<TabId> = model.tabs.iter().map(|t| t.id).collect();
        assert_eq!(resolve_one_based_tab_id(&ids, 0), None);
        assert_eq!(resolve_one_based_tab_id(&ids, 1), Some(primary));
        assert_eq!(resolve_one_based_tab_id(&ids, 2), Some(m1));
        assert_eq!(resolve_one_based_tab_id(&ids, 3), Some(f1));
        assert_eq!(resolve_one_based_tab_id(&ids, 9), None);

        // Closing active tab falls back to its left neighbor.
        assert!(model.close_active());
        assert_eq!(model.active_tab_id, m1);
        assert!(model.close_active());
        assert_eq!(model.active_tab_id, primary);
        assert!(!model.close_active());
    }

    #[test]
    fn clamp_font_config_enforces_spec_bounds() {
        let (size_low, lh_low) = clamp_font_config(6.0, 0.4);
        assert_eq!(size_low, 10.0);
        assert_eq!(lh_low, 1.0);

        let (size_ok, lh_ok) = clamp_font_config(16.0, 1.35);
        assert_eq!(size_ok, 16.0);
        assert_eq!(lh_ok, 1.35);

        let (size_high, lh_high) = clamp_font_config(42.0, 5.0);
        assert_eq!(size_high, 24.0);
        assert_eq!(lh_high, 2.5);
    }
}
