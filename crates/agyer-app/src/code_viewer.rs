use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use agyer_core::fs_guard::{
    is_protected_agy_internal_path, mime_hint_for_path, FileContent, FileMeta,
};
use gpui::{
    div, px, rgb, rgba, uniform_list, AnyElement, App, AppContext, Context, CursorStyle, Entity,
    FocusHandle,
    Focusable, FontStyle, FontWeight, HighlightStyle, Hsla, InteractiveElement, IntoElement,
    KeyDownEvent, ListHorizontalSizingBehavior, MouseButton, ParentElement, Render, Rgba,
    ScrollStrategy, SharedString, Styled, StyledText, Subscription, UnderlineStyle,
    UniformListScrollHandle, Window,
};
use gpui_component::input::{Input, InputEvent, InputState};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle as SyntectFontStyle, Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

use crate::app_types::{AppGlobals, FindInActiveView, SaveActiveFile, TokioRuntimeGlobal};
use crate::image_viewer::split_path_breadcrumb;
use crate::theme::ThemePalette;

pub type ViewerActionCallback = Arc<dyn Fn(&mut Window, &mut App) + Send + Sync>;
pub type ViewerSaveCallback = Arc<dyn Fn(String, &mut Window, &mut App) + Send + Sync>;

/// Maximum single-line byte length fed into `syntect` to avoid pathological regex backtracking
/// on minified single-line bundles.
const MAX_HIGHLIGHT_LINE_BYTES: usize = 4096;

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static THEME_SET: OnceLock<ThemeSet> = OnceLock::new();

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn theme_set() -> &'static ThemeSet {
    THEME_SET.get_or_init(ThemeSet::load_defaults)
}

fn select_syntect_theme(is_dark: bool) -> &'static Theme {
    let ts = theme_set();
    let candidates: &[&str] = if is_dark {
        &["base16-ocean.dark", "base16-eighties.dark", "Solarized (dark)"]
    } else {
        &["InspiredGitHub", "Solarized (light)", "base16-ocean.light"]
    };
    for name in candidates {
        if let Some(theme) = ts.themes.get(*name) {
            return theme;
        }
    }
    ts.themes
        .values()
        .next()
        .expect("syntect default ThemeSet is non-empty")
}

/// Formats byte counts cleanly (`128 B`, `200.0 KB`, `25.8 MB`, `1.25 GB`).
pub(crate) fn format_byte_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats the large-file truncation banner message using actual loaded preview bytes.
pub(crate) fn format_truncation_banner_message(
    total_size_bytes: u64,
    loaded_bytes: u64,
) -> String {
    format!(
        "文件较大（{}），当前仅预览前 {}",
        format_byte_size(total_size_bytes),
        format_byte_size(loaded_bytes)
    )
}

/// Single syntax-highlighted span within a single stripped line.
#[derive(Debug, Clone)]
pub(crate) struct HighlightedSpan {
    pub range: Range<usize>,
    pub color: Hsla,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

/// One highlighted line of code (without trailing `\r` or `\n`).
#[derive(Debug, Clone)]
pub(crate) struct HighlightedLine {
    pub text: String,
    pub spans: Vec<HighlightedSpan>,
}

/// Complete syntax-highlighted output reusable by both `CodeViewerView` and `MarkdownViewerView`.
#[derive(Debug, Clone)]
pub(crate) struct HighlightedDocument {
    pub language: String,
    pub lines: Vec<HighlightedLine>,
}

/// A case-insensitive search hit with guaranteed UTF-8 char-boundary byte offsets in `lines[line_idx]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchMatch {
    pub line_idx: usize,
    pub start_byte: usize,
    pub end_byte: usize,
}

#[derive(Debug, Clone)]
pub enum CodeViewerPayload {
    Loading,
    Text {
        content: String,
        total_size_bytes: u64,
        truncated: bool,
    },
    Binary(FileMeta),
    Error(String),
}

/// Read-only syntax-highlighted code/text viewer and binary metadata card (GEMINI.md §8.1 & §8.2).
pub struct CodeViewerView {
    path: String,
    payload: CodeViewerPayload,
    lines: Arc<Vec<String>>,
    highlighted_spans: Option<Arc<Vec<Vec<HighlightedSpan>>>>,
    highlighted_is_dark: bool,
    highlight_generation: u64,
    detected_language: String,
    encoding_label: String,
    loaded_bytes: u64,
    has_loaded_once: bool,
    loaded_path: Option<String>,
    target_line_start: Option<usize>,
    target_line_end: Option<usize>,
    pending_jump_to_line: Option<usize>,
    search_open: bool,
    search_query: String,
    search_matches: Vec<SearchMatch>,
    active_match_idx: Option<usize>,
    pending_focus_search: bool,
    mono_font_family: SharedString,
    font_size: f32,
    line_height_multiplier: f32,
    palette: ThemePalette,
    home_dir: Option<String>,
    editing: bool,
    saved_content: String,
    is_dirty: bool,
    saving: bool,
    editor_state: Option<Entity<InputState>>,
    editor_subscription: Option<Subscription>,
    editor_needs_sync: bool,
    suppress_editor_change: bool,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    search_focus_handle: FocusHandle,
    on_reload: Option<ViewerActionCallback>,
    on_load_full: Option<ViewerActionCallback>,
    on_save: Option<ViewerSaveCallback>,
}

impl CodeViewerView {
    pub fn new(path: impl Into<String>, palette: ThemePalette, cx: &mut Context<Self>) -> Self {
        let path_str = path.into();
        let (mono_font_family, font_size, line_height_multiplier) = cx
            .try_global::<AppGlobals>()
            .map(|g| {
                (
                    SharedString::from(g.config.terminal.font_family.clone()),
                    g.config.terminal.font_size.clamp(10.0, 24.0),
                    g.config.terminal.line_height.clamp(1.2, 2.0),
                )
            })
            .unwrap_or_else(|| (SharedString::from("Menlo"), 13.0, 1.45));

        let detected_language = detect_language_label(&path_str);

        Self {
            path: path_str,
            payload: CodeViewerPayload::Loading,
            lines: Arc::new(Vec::new()),
            highlighted_spans: None,
            highlighted_is_dark: palette.is_dark,
            highlight_generation: 0,
            detected_language,
            encoding_label: "UTF-8".to_string(),
            loaded_bytes: 0,
            has_loaded_once: false,
            loaded_path: None,
            target_line_start: None,
            target_line_end: None,
            pending_jump_to_line: None,
            search_open: false,
            search_query: String::new(),
            search_matches: Vec::new(),
            active_match_idx: None,
            pending_focus_search: false,
            mono_font_family,
            font_size,
            line_height_multiplier,
            palette,
            home_dir: dirs::home_dir().and_then(|p| p.to_str().map(str::to_string)),
            editing: false,
            saved_content: String::new(),
            is_dirty: false,
            saving: false,
            editor_state: None,
            editor_subscription: None,
            editor_needs_sync: false,
            suppress_editor_change: false,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            search_focus_handle: cx.focus_handle(),
            on_reload: None,
            on_load_full: None,
            on_save: None,
        }
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &str {
        &self.path
    }

    #[allow(dead_code)]
    pub fn detected_language(&self) -> &str {
        &self.detected_language
    }

    #[allow(dead_code)]
    pub fn is_search_open(&self) -> bool {
        self.search_open
    }

    pub fn set_font_config(
        &mut self,
        family: impl Into<String>,
        font_size: f32,
        line_height: f32,
        cx: &mut Context<Self>,
    ) {
        self.mono_font_family = SharedString::from(family.into());
        self.font_size = font_size.clamp(10.0, 24.0);
        self.line_height_multiplier = line_height.clamp(1.2, 2.0);
        cx.notify();
    }

    pub fn set_palette(&mut self, palette: ThemePalette, cx: &mut Context<Self>) {
        let theme_changed = self.palette.is_dark != palette.is_dark;
        self.palette = palette;
        if theme_changed && matches!(self.payload, CodeViewerPayload::Text { .. }) {
            self.schedule_highlight(cx);
        }
        cx.notify();
    }

    #[allow(dead_code)]
    pub fn set_loading(&mut self, cx: &mut Context<Self>) {
        self.highlight_generation = self.highlight_generation.wrapping_add(1);
        self.payload = CodeViewerPayload::Loading;
        self.loaded_bytes = 0;
        self.lines = Arc::new(Vec::new());
        self.highlighted_spans = None;
        self.search_matches.clear();
        self.active_match_idx = None;
        cx.notify();
    }

    pub fn set_content(&mut self, file: FileContent, cx: &mut Context<Self>) {
        let is_valid_utf8 = std::str::from_utf8(&file.bytes).is_ok();
        self.loaded_bytes = file.bytes.len() as u64;
        let text = String::from_utf8_lossy(&file.bytes).into_owned();
        let lines = split_lines_lossless(&text);
        let line_count = lines.len();

        let is_same_file_reload =
            self.has_loaded_once && self.loaded_path.as_deref() == Some(file.path.as_str());
        if !file.path.is_empty() {
            self.path = file.path.clone();
            self.loaded_path = Some(file.path.clone());
        } else {
            self.loaded_path = Some(self.path.clone());
        }
        self.has_loaded_once = true;
        self.encoding_label = if is_valid_utf8 {
            "UTF-8".to_string()
        } else {
            "UTF-8 (Lossy)".to_string()
        };
        self.detected_language = detect_language_label(&self.path);
        self.lines = Arc::new(lines);
        self.saved_content = text.clone();
        self.is_dirty = false;
        self.saving = false;
        self.editor_needs_sync = true;
        self.payload = CodeViewerPayload::Text {
            content: text,
            total_size_bytes: file.total_size_bytes,
            truncated: file.truncated,
        };

        // Recompute active search matches without forcibly jumping scroll on FSEvents auto-reload.
        if !self.search_query.is_empty() {
            self.search_matches = find_search_matches(&self.lines, &self.search_query);
            if self.search_matches.is_empty() {
                self.active_match_idx = None;
            } else {
                let prev = self.active_match_idx.unwrap_or(0);
                self.active_match_idx = Some(prev.min(self.search_matches.len() - 1));
            }
        } else {
            self.search_matches.clear();
            self.active_match_idx = None;
        }

        // Preserve scroll position on same-file reload; only jump if an explicit line jump is queued.
        if let Some(target_one_based) = self.pending_jump_to_line.take() {
            if line_count > 0 {
                let idx = target_one_based.saturating_sub(1).min(line_count - 1);
                self.scroll_handle
                    .scroll_to_item_strict(idx, ScrollStrategy::Center);
            }
        } else if !is_same_file_reload {
            if let Some(target_one_based) = self.target_line_start {
                if line_count > 0 {
                    let idx = target_one_based.saturating_sub(1).min(line_count - 1);
                    self.scroll_handle
                        .scroll_to_item_strict(idx, ScrollStrategy::Center);
                }
            }
        }

        // Keep previous highlight spans untouched until new async pass finishes (or clear on different file).
        if !is_same_file_reload {
            self.highlighted_spans = None;
        }
        self.schedule_highlight(cx);
        cx.notify();
    }

    pub fn set_binary_meta(&mut self, meta: FileMeta, cx: &mut Context<Self>) {
        self.highlight_generation = self.highlight_generation.wrapping_add(1);
        self.loaded_bytes = 0;
        self.lines = Arc::new(Vec::new());
        self.highlighted_spans = None;
        self.search_matches.clear();
        self.active_match_idx = None;
        self.payload = CodeViewerPayload::Binary(meta);
        cx.notify();
    }

    pub fn set_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.highlight_generation = self.highlight_generation.wrapping_add(1);
        self.loaded_bytes = 0;
        self.lines = Arc::new(Vec::new());
        self.highlighted_spans = None;
        self.search_matches.clear();
        self.active_match_idx = None;
        self.payload = CodeViewerPayload::Error(message.into());
        cx.notify();
    }

    pub fn jump_to_line(
        &mut self,
        line_start: Option<usize>,
        line_end: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        self.target_line_start = line_start;
        self.target_line_end = line_end.or(line_start);

        if let Some(one_based) = line_start {
            if !self.lines.is_empty() {
                let idx = one_based.saturating_sub(1).min(self.lines.len() - 1);
                self.scroll_handle
                    .scroll_to_item_strict(idx, ScrollStrategy::Center);
                self.pending_jump_to_line = None;
            } else {
                self.pending_jump_to_line = Some(one_based);
            }
        }
        cx.notify();
    }

    pub fn set_on_reload(&mut self, cb: ViewerActionCallback) {
        self.on_reload = Some(cb);
    }

    pub fn set_on_load_full(&mut self, cb: ViewerActionCallback) {
        self.on_load_full = Some(cb);
    }

    pub fn set_on_save(&mut self, cb: ViewerSaveCallback) {
        self.on_save = Some(cb);
    }

    pub fn set_home_dir(&mut self, home_dir: Option<String>) {
        self.home_dir = home_dir;
    }

    pub fn is_dirty(&self) -> bool {
        self.is_dirty
    }

    pub fn is_read_only_internal(&self) -> bool {
        is_protected_agy_internal_path(&self.path, self.home_dir.as_deref())
    }

    pub fn can_edit(&self) -> bool {
        matches!(self.payload, CodeViewerPayload::Text { truncated: false, .. })
            && !self.is_read_only_internal()
    }

    pub fn toggle_editing(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.payload, CodeViewerPayload::Text { truncated: false, .. }) {
            return;
        }
        self.editing = !self.editing;
        if self.editing {
            self.editor_needs_sync = true;
        } else {
            self.schedule_highlight(cx);
        }
        cx.notify();
    }

    pub fn trigger_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_edit() || self.saving {
            return;
        }
        let content = match &self.payload {
            CodeViewerPayload::Text { content, .. } => content.clone(),
            _ => return,
        };
        if let Some(cb) = self.on_save.clone() {
            self.saving = true;
            cx.notify();
            cb(content, window, cx);
        }
    }

    pub fn mark_saved(
        &mut self,
        saved_text: String,
        total_size_bytes: u64,
        cx: &mut Context<Self>,
    ) {
        self.saving = false;
        self.saved_content = saved_text;
        if let CodeViewerPayload::Text {
            content,
            total_size_bytes: total,
            ..
        } = &mut self.payload
        {
            *total = total_size_bytes;
            self.loaded_bytes = total_size_bytes;
            self.is_dirty = *content != self.saved_content;
        } else {
            self.is_dirty = false;
        }
        cx.notify();
    }

    pub fn mark_save_failed(&mut self, cx: &mut Context<Self>) {
        self.saving = false;
        cx.notify();
    }

    fn ensure_editor_synced(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editing || !matches!(self.payload, CodeViewerPayload::Text { truncated: false, .. }) {
            return;
        }
        if self.editor_state.is_none() {
            let state = cx.new(|cx| {
                InputState::new(window, cx)
                    .code_editor("plain")
                    .line_number(true)
                    .soft_wrap(false)
            });
            let sub = cx.subscribe(&state, |this, state, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.handle_editor_change(&state, cx);
                }
            });
            self.editor_state = Some(state);
            self.editor_subscription = Some(sub);
            self.editor_needs_sync = true;
        }
        if self.editor_needs_sync {
            self.editor_needs_sync = false;
            if let (Some(state), CodeViewerPayload::Text { content, .. }) =
                (self.editor_state.clone(), &self.payload)
            {
                let text = content.clone();
                self.suppress_editor_change = true;
                state.update(cx, |s, cx| {
                    s.set_value(text, window, cx);
                });
                self.suppress_editor_change = false;
            }
        }
    }

    fn handle_editor_change(&mut self, state: &Entity<InputState>, cx: &mut Context<Self>) {
        if self.suppress_editor_change || !self.can_edit() {
            return;
        }
        let next = state.read(cx).value().to_string();
        if let CodeViewerPayload::Text { content, .. } = &mut self.payload {
            if *content == next {
                return;
            }
            *content = next;
            self.lines = Arc::new(split_lines_lossless(content));
            self.is_dirty = *content != self.saved_content;
            cx.notify();
        }
    }

    pub fn toggle_search(&mut self, cx: &mut Context<Self>) {
        self.search_open = !self.search_open;
        if self.search_open {
            self.pending_focus_search = true;
            if !self.search_query.is_empty() {
                self.recompute_search(true);
            }
        } else {
            self.pending_focus_search = false;
        }
        cx.notify();
    }

    pub fn close_search(&mut self, cx: &mut Context<Self>) {
        if self.search_open {
            self.search_open = false;
            self.pending_focus_search = false;
            cx.notify();
        }
    }

    #[allow(dead_code)]
    pub fn set_search_query(&mut self, query: impl Into<String>, cx: &mut Context<Self>) {
        self.search_query = query.into();
        self.recompute_search(true);
        cx.notify();
    }

    pub fn next_match(&mut self, cx: &mut Context<Self>) {
        if self.search_matches.is_empty() {
            return;
        }
        let next = match self.active_match_idx {
            Some(idx) => (idx + 1) % self.search_matches.len(),
            None => 0,
        };
        self.active_match_idx = Some(next);
        let line_idx = self.search_matches[next].line_idx;
        self.scroll_handle
            .scroll_to_item_strict(line_idx, ScrollStrategy::Center);
        cx.notify();
    }

    pub fn prev_match(&mut self, cx: &mut Context<Self>) {
        if self.search_matches.is_empty() {
            return;
        }
        let prev = match self.active_match_idx {
            Some(0) | None => self.search_matches.len() - 1,
            Some(idx) => idx - 1,
        };
        self.active_match_idx = Some(prev);
        let line_idx = self.search_matches[prev].line_idx;
        self.scroll_handle
            .scroll_to_item_strict(line_idx, ScrollStrategy::Center);
        cx.notify();
    }

    fn open_search_focused(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_open = true;
        self.pending_focus_search = false;
        window.focus(&self.search_focus_handle);
        if !self.search_query.is_empty() {
            self.recompute_search(false);
        }
        cx.notify();
    }

    fn recompute_search(&mut self, scroll_to_first: bool) {
        self.search_matches = find_search_matches(&self.lines, &self.search_query);
        if self.search_matches.is_empty() {
            self.active_match_idx = None;
        } else {
            self.active_match_idx = Some(0);
            if scroll_to_first {
                let line_idx = self.search_matches[0].line_idx;
                self.scroll_handle
                    .scroll_to_item_strict(line_idx, ScrollStrategy::Center);
            }
        }
    }

    fn handle_search_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;

        if key == "escape" {
            self.close_search(cx);
            window.focus(&self.focus_handle);
            return;
        }
        if key == "enter" {
            if mods.shift {
                self.prev_match(cx);
            } else {
                self.next_match(cx);
            }
            return;
        }
        if key == "backspace" {
            if mods.platform {
                self.search_query.clear();
            } else {
                self.search_query.pop();
            }
            self.recompute_search(true);
            cx.notify();
            return;
        }
        if mods.platform && key.eq_ignore_ascii_case("v") {
            if let Some(pasted) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let first_line = pasted.lines().next().unwrap_or("");
                if !first_line.is_empty() {
                    self.search_query.push_str(first_line);
                    self.recompute_search(true);
                    cx.notify();
                }
            }
            return;
        }
        if !mods.platform && !mods.control && !mods.alt {
            if let Some(ch) = event.keystroke.key_char.as_deref() {
                if !ch.is_empty() && !ch.chars().all(|c| c.is_control()) {
                    self.search_query.push_str(ch);
                    self.recompute_search(true);
                    cx.notify();
                }
            }
        }
    }

    fn schedule_highlight(&mut self, cx: &mut Context<Self>) {
        let content = match &self.payload {
            CodeViewerPayload::Text { content, .. } => content.clone(),
            _ => return,
        };
        self.highlight_generation = self.highlight_generation.wrapping_add(1);
        let gen = self.highlight_generation;
        let path_hint = self.path.clone();
        let is_dark = self.palette.is_dark;

        let tokio_handle = cx
            .try_global::<TokioRuntimeGlobal>()
            .map(|g| g.handle.clone());

        cx.spawn(async move |weak, cx| {
            let doc = if let Some(handle) = tokio_handle {
                handle
                    .spawn_blocking(move || highlight_code_lines(&content, &path_hint, is_dark))
                    .await
                    .ok()
            } else {
                Some(
                    cx.background_executor()
                        .spawn(async move { highlight_code_lines(&content, &path_hint, is_dark) })
                        .await,
                )
            };

            let Some(doc) = doc else {
                return;
            };
            let spans: Vec<Vec<HighlightedSpan>> =
                doc.lines.into_iter().map(|line| line.spans).collect();
            let lang = doc.language;

            let _ = weak.update(cx, |this, cx| {
                if this.highlight_generation != gen {
                    return;
                }
                this.detected_language = lang;
                this.highlighted_spans = Some(Arc::new(spans));
                this.highlighted_is_dark = is_dark;
                cx.notify();
            });
        })
        .detach();
    }

    fn is_line_targeted(&self, one_based_line: usize) -> bool {
        match (self.target_line_start, self.target_line_end) {
            (Some(start), Some(end)) => {
                let (lo, hi) = if start <= end {
                    (start, end)
                } else {
                    (end, start)
                };
                one_based_line >= lo && one_based_line <= hi
            }
            (Some(start), None) => one_based_line == start,
            _ => false,
        }
    }

    fn matches_for_line(&self, line_idx: usize) -> Vec<(Range<usize>, bool)> {
        if self.search_matches.is_empty() {
            return Vec::new();
        }
        let start = self
            .search_matches
            .partition_point(|m| m.line_idx < line_idx);
        let mut out = Vec::new();
        for (offset, m) in self.search_matches[start..].iter().enumerate() {
            if m.line_idx != line_idx {
                break;
            }
            let global_idx = start + offset;
            let is_active = self.active_match_idx == Some(global_idx);
            out.push((m.start_byte..m.end_byte, is_active));
        }
        out
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let (dir_part, file_name) = split_path_breadcrumb(&self.path);

        let line_badge = match (self.target_line_start, self.target_line_end) {
            (Some(s), Some(e)) if e > s => Some(format!("L{s}-L{e}")),
            (Some(s), _) => Some(format!("L{s}")),
            _ => None,
        };

        let mut left = div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .overflow_hidden();

        if !dir_part.is_empty() {
            left = left.child(
                div()
                    .text_xs()
                    .text_color(palette.text_muted)
                    .truncate()
                    .child(dir_part),
            );
        }
        left = left.child(
            div()
                .text_xs()
                .text_color(palette.text_primary)
                .flex_shrink_0()
                .child(file_name),
        );
        if self.is_read_only_internal() {
            left = left.child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(palette.surface_bg)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .text_xs()
                    .text_color(palette.text_muted)
                    .flex_shrink_0()
                    .child("(只读)"),
            );
        } else if self.is_dirty {
            left = left.child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(palette.warning_bg)
                    .text_xs()
                    .text_color(palette.warning_fg)
                    .flex_shrink_0()
                    .child("● 未保存"),
            );
        }
        if let Some(badge) = line_badge {
            left = left.child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(palette.accent_soft_bg)
                    .text_xs()
                    .text_color(palette.accent)
                    .flex_shrink_0()
                    .child(badge),
            );
        }

        let mut right = div().flex().items_center().gap(px(8.0)).flex_shrink_0();

        match &self.payload {
            CodeViewerPayload::Text {
                total_size_bytes, ..
            } => {
                right = right
                    .child(
                        div()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(palette.surface_bg)
                            .border_1()
                            .border_color(palette.border_subtle)
                            .text_xs()
                            .text_color(palette.text_secondary)
                            .child(self.detected_language.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.text_muted)
                            .child(self.encoding_label.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.text_muted)
                            .child(format!("{} 行", self.lines.len())),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.text_muted)
                            .child(format_byte_size(*total_size_bytes)),
                    );

                let is_full_text = matches!(self.payload, CodeViewerPayload::Text { truncated: false, .. });
                if is_full_text {
                    let is_editing = self.editing;
                    let can_edit = self.can_edit();
                    let is_dirty = self.is_dirty;
                    let is_saving = self.saving;
                    let toggle_label = if can_edit {
                        if is_editing { "完成" } else { "编辑" }
                    } else if is_editing {
                        "退出选中"
                    } else {
                        "选中复制"
                    };

                    right = right.child(
                        div()
                            .id("code-edit-toggle-btn")
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(if is_editing {
                                palette.accent_soft_bg
                            } else {
                                palette.surface_bg
                            })
                            .hover(move |s| s.bg(palette.surface_hover_bg))
                            .border_1()
                            .border_color(if is_editing {
                                palette.accent
                            } else {
                                palette.border_subtle
                            })
                            .cursor(CursorStyle::PointingHand)
                            .text_xs()
                            .text_color(if is_editing {
                                palette.accent
                            } else {
                                palette.text_secondary
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.toggle_editing(cx);
                                }),
                            )
                            .child(toggle_label),
                    );

                    if can_edit && (is_editing || is_dirty) {
                        right = right.child(
                            div()
                                .id("code-save-btn")
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(4.0))
                                .bg(if is_dirty {
                                    palette.accent_soft_bg
                                } else {
                                    palette.surface_bg
                                })
                                .hover(move |s| s.bg(palette.surface_hover_bg))
                                .border_1()
                                .border_color(if is_dirty {
                                    palette.accent
                                } else {
                                    palette.border_subtle
                                })
                                .cursor(CursorStyle::PointingHand)
                                .text_xs()
                                .text_color(if is_dirty {
                                    palette.accent
                                } else {
                                    palette.text_secondary
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        this.trigger_save(window, cx);
                                    }),
                                )
                                .child(if is_saving { "保存中..." } else { "保存" }),
                        );
                    }
                }
            }
            CodeViewerPayload::Binary(meta) => {
                right = right.child(
                    div()
                        .text_xs()
                        .text_color(palette.text_muted)
                        .child(format_byte_size(meta.size_bytes)),
                );
            }
            CodeViewerPayload::Loading => {
                right = right.child(
                    div()
                        .text_xs()
                        .text_color(palette.text_muted)
                        .child("加载中..."),
                );
            }
            CodeViewerPayload::Error(_) => {}
        }

        let search_active = self.search_open;
        right = right.child(
            div()
                .id("code-search-toggle-btn")
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(4.0))
                .bg(if search_active {
                    palette.accent_soft_bg
                } else {
                    palette.surface_bg
                })
                .hover(move |s| s.bg(palette.surface_hover_bg))
                .border_1()
                .border_color(if search_active {
                    palette.accent
                } else {
                    palette.border_subtle
                })
                .cursor(CursorStyle::PointingHand)
                .text_xs()
                .text_color(if search_active {
                    palette.accent
                } else {
                    palette.text_secondary
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        if this.search_open {
                            this.close_search(cx);
                            window.focus(&this.focus_handle);
                        } else {
                            this.open_search_focused(window, cx);
                        }
                    }),
                )
                .child("搜索"),
        );

        let reload_cb = self.on_reload.clone();
        right = right.child(
            div()
                .id("code-reload-btn")
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(4.0))
                .bg(palette.surface_bg)
                .hover(move |s| s.bg(palette.surface_hover_bg))
                .border_1()
                .border_color(palette.border_subtle)
                .cursor(CursorStyle::PointingHand)
                .text_xs()
                .text_color(palette.text_secondary)
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    if let Some(cb) = &reload_cb {
                        cb(window, cx);
                    }
                })
                .child("刷新"),
        );

        div()
            .h(px(38.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .bg(palette.sidebar_bg)
            .border_b_1()
            .border_color(palette.border)
            .child(left)
            .child(right)
    }

    fn render_truncation_banner(&self, total_size_bytes: u64) -> impl IntoElement {
        let palette = self.palette;
        let on_load_full = self.on_load_full.clone();
        let message = format_truncation_banner_message(total_size_bytes, self.loaded_bytes);

        div()
            .px(px(14.0))
            .py(px(8.0))
            .bg(palette.warning_bg)
            .border_b_1()
            .border_color(palette.border)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .text_xs()
                    .text_color(palette.warning_fg)
                    .child(message),
            )
            .child(
                div()
                    .id("code-load-full-btn")
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded(px(5.0))
                    .bg(palette.surface_bg)
                    .hover(move |s| s.bg(palette.surface_hover_bg))
                    .border_1()
                    .border_color(palette.warning_fg)
                    .cursor(CursorStyle::PointingHand)
                    .text_xs()
                    .text_color(palette.text_primary)
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        if let Some(cb) = &on_load_full {
                            cb(window, cx);
                        }
                    })
                    .child("加载完整文件"),
            )
    }

    fn render_search_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let is_focused = self.search_focus_handle.is_focused(window);
        let match_count = self.search_matches.len();
        let counter_text = if self.search_query.is_empty() {
            "输入关键词".to_string()
        } else if match_count == 0 {
            "0 / 0".to_string()
        } else {
            format!("{} / {}", self.active_match_idx.unwrap_or(0) + 1, match_count)
        };
        let counter_color = if !self.search_query.is_empty() && match_count == 0 {
            palette.danger_fg
        } else {
            palette.text_secondary
        };

        let query_display = if self.search_query.is_empty() {
            div()
                .text_xs()
                .text_color(palette.text_muted)
                .child("在文件中查找... (Enter 下一个, Shift+Enter 上一个, Esc 关闭)")
        } else {
            let mut row = div()
                .flex()
                .items_center()
                .text_xs()
                .text_color(palette.text_primary)
                .child(self.search_query.clone());
            if is_focused {
                row = row.child(div().w(px(1.5)).h(px(13.0)).ml(px(1.0)).bg(palette.accent));
            }
            row
        };

        div()
            .px(px(12.0))
            .py(px(6.0))
            .bg(palette.sidebar_secondary_bg)
            .border_b_1()
            .border_color(palette.border)
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .id("code-search-input")
                    .track_focus(&self.search_focus_handle)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, _cx| {
                            window.focus(&this.search_focus_handle);
                        }),
                    )
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.handle_search_key_down(event, window, cx);
                    }))
                    .flex_1()
                    .max_w(px(420.0))
                    .h(px(26.0))
                    .px(px(8.0))
                    .rounded(px(5.0))
                    .bg(palette.window_bg)
                    .border_1()
                    .border_color(if is_focused {
                        palette.accent
                    } else {
                        palette.border
                    })
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .cursor(CursorStyle::IBeam)
                    .child(query_display),
            )
            .child(
                div()
                    .min_w(px(64.0))
                    .text_xs()
                    .text_color(counter_color)
                    .child(counter_text),
            )
            .child(
                div()
                    .id("code-search-prev")
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .bg(palette.surface_bg)
                    .hover(move |s| s.bg(palette.surface_hover_bg))
                    .border_1()
                    .border_color(palette.border_subtle)
                    .cursor(CursorStyle::PointingHand)
                    .text_xs()
                    .text_color(palette.text_primary)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.prev_match(cx)),
                    )
                    .child("↑"),
            )
            .child(
                div()
                    .id("code-search-next")
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .bg(palette.surface_bg)
                    .hover(move |s| s.bg(palette.surface_hover_bg))
                    .border_1()
                    .border_color(palette.border_subtle)
                    .cursor(CursorStyle::PointingHand)
                    .text_xs()
                    .text_color(palette.text_primary)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.next_match(cx)),
                    )
                    .child("↓"),
            )
            .child(
                div()
                    .id("code-search-close")
                    .px(px(7.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .bg(palette.surface_bg)
                    .hover(move |s| s.bg(palette.surface_hover_bg))
                    .border_1()
                    .border_color(palette.border_subtle)
                    .cursor(CursorStyle::PointingHand)
                    .text_xs()
                    .text_color(palette.text_secondary)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.close_search(cx);
                            window.focus(&this.focus_handle);
                        }),
                    )
                    .child("×"),
            )
    }

    fn render_binary_card(&self, meta: &FileMeta) -> impl IntoElement {
        let palette = self.palette;
        let mime = meta
            .mime_hint
            .clone()
            .or_else(|| mime_hint_for_path(&meta.path, meta.kind))
            .unwrap_or_else(|| "application/octet-stream".to_string());

        div()
            .flex_1()
            .size_full()
            .p(px(24.0))
            .bg(palette.window_bg)
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .max_w(px(520.0))
                    .w_full()
                    .p(px(24.0))
                    .rounded(px(12.0))
                    .bg(palette.surface_bg)
                    .border_1()
                    .border_color(palette.border)
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(palette.warning_bg)
                                    .text_xs()
                                    .text_color(palette.warning_fg)
                                    .child("BINARY"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(palette.text_primary)
                                    .child("二进制文件不支持文本预览"),
                            ),
                    )
                    .child(
                        div()
                            .h(px(1.0))
                            .w_full()
                            .bg(palette.border_subtle),
                    )
                    .child(meta_row("路径", &meta.path, palette))
                    .child(meta_row("大小", &format_byte_size(meta.size_bytes), palette))
                    .child(meta_row("MIME / 类型", &mime, palette)),
            )
    }

    fn render_code_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let line_count = self.lines.len();
        if line_count == 0 {
            return div()
                .flex_1()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(palette.window_bg)
                .child(
                    div()
                        .text_sm()
                        .text_color(palette.text_muted)
                        .child("（空文件）"),
                )
                .into_any_element();
        }

        let digits = line_count.to_string().len().max(4);
        let gutter_width = (digits as f32) * (self.font_size * 0.64) + 24.0;
        let row_height = (self.font_size * self.line_height_multiplier).ceil().max(18.0);
        let font_family = self.mono_font_family.clone();
        let font_size = self.font_size;

        uniform_list(
            "code-viewer-virtual-lines",
            line_count,
            cx.processor(move |this, range: Range<usize>, _window, _cx| {
                let palette = this.palette;
                let spans_opt = this.highlighted_spans.as_ref();
                let mut rows: Vec<AnyElement> = Vec::with_capacity(range.len());

                for line_idx in range {
                    let one_based = line_idx + 1;
                    let line_text = this
                        .lines
                        .get(line_idx)
                        .map(String::as_str)
                        .unwrap_or("");
                    let is_targeted = this.is_line_targeted(one_based);
                    let line_matches = this.matches_for_line(line_idx);
                    let syntax_spans: &[HighlightedSpan] = spans_opt
                        .and_then(|all| all.get(line_idx))
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);

                    let row_bg = if is_targeted {
                        palette.accent_soft_bg
                    } else {
                        palette.window_bg
                    };
                    let gutter_text_color = if is_targeted {
                        palette.accent
                    } else {
                        palette.text_muted
                    };

                    let display_text = if line_text.is_empty() {
                        " ".to_string()
                    } else {
                        line_text.to_string()
                    };

                    let highlights = if line_text.is_empty() {
                        Vec::new()
                    } else {
                        build_line_highlights(line_text, syntax_spans, &line_matches, &palette)
                    };

                    let styled = if highlights.is_empty() {
                        StyledText::new(display_text)
                    } else {
                        StyledText::new(display_text).with_highlights(highlights)
                    };

                    let gutter = div()
                        .w(px(gutter_width))
                        .h(px(row_height))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .bg(if is_targeted {
                            palette.accent_soft_bg
                        } else {
                            palette.sidebar_secondary_bg
                        })
                        .border_r_1()
                        .border_color(palette.border_subtle)
                        .child(div().w(px(3.0)).h_full().flex_shrink_0().bg(if is_targeted {
                            palette.accent
                        } else {
                            rgba(0x00000000).into()
                        }))
                        .child(
                            div()
                                .flex_1()
                                .pr(px(12.0))
                                .pl(px(4.0))
                                .flex()
                                .justify_end()
                                .text_color(gutter_text_color)
                                .child(one_based.to_string()),
                        );

                    let row = div()
                        .h(px(row_height))
                        .min_w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .bg(row_bg)
                        .font_family(font_family.clone())
                        .text_size(px(font_size))
                        .line_height(px(row_height))
                        .whitespace_nowrap()
                        .child(gutter)
                        .child(
                            div()
                                .pl(px(14.0))
                                .pr(px(28.0))
                                .h(px(row_height))
                                .flex()
                                .items_center()
                                .text_color(palette.text_primary)
                                .child(styled),
                        );

                    rows.push(row.into_any_element());
                }
                rows
            }),
        )
        .track_scroll(self.scroll_handle.clone())
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .flex_1()
        .size_full()
        .bg(palette.window_bg)
        .into_any_element()
    }
}

impl Focusable for CodeViewerView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CodeViewerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_editor_synced(window, cx);

        if self.pending_focus_search {
            self.pending_focus_search = false;
            window.focus(&self.search_focus_handle);
        }

        let mut root = div()
            .id("code-viewer-root")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &FindInActiveView, window, cx| {
                this.open_search_focused(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SaveActiveFile, window, cx| {
                this.trigger_save(window, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(self.palette.window_bg)
            .text_color(self.palette.text_primary)
            .child(self.render_toolbar(cx));

        if let CodeViewerPayload::Text {
            total_size_bytes,
            truncated: true,
            ..
        } = &self.payload
        {
            root = root.child(self.render_truncation_banner(*total_size_bytes));
        }

        if self.search_open && matches!(self.payload, CodeViewerPayload::Text { .. }) {
            root = root.child(self.render_search_bar(window, cx));
        }

        match &self.payload {
            CodeViewerPayload::Loading => {
                root = root.child(
                    div()
                        .flex_1()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .px(px(16.0))
                                .py(px(10.0))
                                .rounded(px(8.0))
                                .bg(self.palette.surface_bg)
                                .border_1()
                                .border_color(self.palette.border)
                                .text_sm()
                                .text_color(self.palette.text_secondary)
                                .child("正在加载文件..."),
                        ),
                );
            }
            CodeViewerPayload::Text { truncated, .. } => {
                if self.editing && !*truncated {
                    if let Some(editor) = &self.editor_state {
                        let read_only = !self.can_edit();
                        root = root.child(
                            div()
                                .flex_1()
                                .size_full()
                                .min_h(px(0.0))
                                .bg(self.palette.window_bg)
                                .font_family(self.mono_font_family.clone())
                                .text_size(px(self.font_size))
                                .text_color(self.palette.text_primary)
                                .child(
                                    Input::new(editor)
                                        .disabled(read_only)
                                        .h_full()
                                        .appearance(false)
                                        .bordered(false)
                                        .focus_bordered(false),
                                ),
                        );
                    } else {
                        root = root.child(self.render_code_list(cx));
                    }
                } else {
                    root = root.child(self.render_code_list(cx));
                }
            }
            CodeViewerPayload::Binary(meta) => {
                root = root.child(self.render_binary_card(meta));
            }
            CodeViewerPayload::Error(err) => {
                root = root.child(
                    div()
                        .flex_1()
                        .size_full()
                        .p(px(24.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .max_w(px(520.0))
                                .p(px(20.0))
                                .rounded(px(10.0))
                                .bg(self.palette.surface_bg)
                                .border_1()
                                .border_color(self.palette.border)
                                .flex()
                                .flex_col()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(self.palette.danger_fg)
                                        .child("无法读取文件内容"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(self.palette.text_secondary)
                                        .child(err.clone()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(self.palette.text_muted)
                                        .child(self.path.clone()),
                                ),
                        ),
                );
            }
        }

        root
    }
}

fn meta_row(label: &str, value: &str, palette: ThemePalette) -> impl IntoElement {
    div()
        .flex()
        .items_start()
        .gap(px(12.0))
        .child(
            div()
                .w(px(90.0))
                .flex_shrink_0()
                .text_xs()
                .text_color(palette.text_muted)
                .child(label.to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .text_xs()
                .text_color(palette.text_primary)
                .child(value.to_string()),
        )
}

/// Splits text into lines with trailing `\r` / `\n` stripped, matching 1-based line numbers.
pub(crate) fn split_lines_lossless(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    LinesWithEndings::from(text)
        .map(|line| {
            line.trim_end_matches('\n')
                .trim_end_matches('\r')
                .to_string()
        })
        .collect()
}

/// Resolves a human-readable language label from a file path or fenced code language hint.
pub(crate) fn detect_language_label(hint: &str) -> String {
    let (_, label) = resolve_syntax_and_label(hint);
    label
}

fn resolve_syntax_and_label(hint: &str) -> (&'static SyntaxReference, String) {
    let ss = syntax_set();
    let trimmed = hint.trim();
    if trimmed.is_empty() {
        return (ss.find_syntax_plain_text(), "Plain Text".to_string());
    }

    let path = Path::new(trimmed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed);
    let lower_name = file_name.to_ascii_lowercase();
    let ext_or_token = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| lower_name.clone());

    // Special filename matches (Dockerfile, Makefile, Cargo.lock, etc.)
    if lower_name == "dockerfile" || lower_name.starts_with("dockerfile.") || ext_or_token == "dockerfile" {
        let syn = ss
            .find_syntax_by_name("Dockerfile")
            .or_else(|| ss.find_syntax_by_extension("sh"))
            .unwrap_or_else(|| ss.find_syntax_plain_text());
        return (syn, "Dockerfile".to_string());
    }
    if lower_name == "makefile" || lower_name == "gnumakefile" || ext_or_token == "mk" {
        let syn = ss
            .find_syntax_by_name("Makefile")
            .or_else(|| ss.find_syntax_by_extension("mk"))
            .unwrap_or_else(|| ss.find_syntax_plain_text());
        return (syn, "Makefile".to_string());
    }

    let mapped: Option<(&str, &[&str])> = match ext_or_token.as_str() {
        "rs" | "rust" => Some(("Rust", &["rs"])),
        "py" | "pyi" | "python" => Some(("Python", &["py"])),
        "js" | "mjs" | "cjs" | "jsx" | "javascript" => Some(("JavaScript", &["js"])),
        "ts" | "mts" | "cts" | "tsx" | "typescript" => Some(("TypeScript", &["ts", "js"])),
        "go" | "golang" => Some(("Go", &["go"])),
        "c" | "h" => Some(("C", &["c"])),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "c++" => Some(("C++", &["cpp"])),
        "java" => Some(("Java", &["java"])),
        "swift" => Some(("Swift", &["swift", "rs", "c"])),
        "sh" | "bash" | "zsh" | "fish" | "shell" => Some(("Shell", &["sh"])),
        "sql" => Some(("SQL", &["sql"])),
        "json" | "jsonc" => Some(("JSON", &["json"])),
        "yaml" | "yml" => Some(("YAML", &["yaml"])),
        "toml" | "lock" => Some(("TOML", &["toml", "ini", "yaml"])),
        "xml" | "plist" | "svg" => Some(("XML", &["xml"])),
        "html" | "htm" => Some(("HTML", &["html"])),
        "css" | "scss" | "less" => Some(("CSS", &["css"])),
        "md" | "markdown" | "mdown" | "mkd" => Some(("Markdown", &["md"])),
        "mermaid" | "mmd" => Some(("Mermaid", &["yaml", "txt"])),
        "log" => Some(("Log", &["log", "txt"])),
        "txt" | "text" | "plain" => Some(("Plain Text", &["txt"])),
        _ => None,
    };

    if let Some((label, exts)) = mapped {
        for ext in exts {
            if let Some(syn) = ss.find_syntax_by_extension(ext) {
                return (syn, label.to_string());
            }
        }
        return (ss.find_syntax_plain_text(), label.to_string());
    }

    if let Some(syn) = ss
        .find_syntax_by_extension(&ext_or_token)
        .or_else(|| ss.find_syntax_by_token(&ext_or_token))
        .or_else(|| ss.find_syntax_by_name(trimmed))
    {
        return (syn, syn.name.clone());
    }

    (ss.find_syntax_plain_text(), "Plain Text".to_string())
}

/// Highlights code into per-line spans using `syntect` (shared with `markdown_viewer.rs`).
pub(crate) fn highlight_code_lines(code: &str, hint: &str, is_dark: bool) -> HighlightedDocument {
    let ss = syntax_set();
    let (syntax, language) = resolve_syntax_and_label(hint);
    let theme = select_syntect_theme(is_dark);

    if code.is_empty() {
        return HighlightedDocument {
            language,
            lines: Vec::new(),
        };
    }

    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut out_lines = Vec::new();

    for raw_line in LinesWithEndings::from(code) {
        let stripped = raw_line.trim_end_matches('\n').trim_end_matches('\r');
        let line_len = stripped.len();

        let spans = if line_len == 0 || line_len > MAX_HIGHLIGHT_LINE_BYTES {
            Vec::new()
        } else {
            match highlighter.highlight_line(raw_line, ss) {
                Ok(ranges) => {
                    let mut line_spans = Vec::with_capacity(ranges.len());
                    let mut byte_offset = 0usize;
                    for (style, slice) in ranges {
                        let slice_len = slice.len();
                        let start = byte_offset;
                        let end = (byte_offset + slice_len).min(line_len);
                        byte_offset += slice_len;

                        if start >= end || start >= line_len {
                            continue;
                        }
                        if !stripped.is_char_boundary(start) || !stripped.is_char_boundary(end) {
                            continue;
                        }

                        let fg = style.foreground;
                        let color: Hsla = Rgba {
                            r: fg.r as f32 / 255.0,
                            g: fg.g as f32 / 255.0,
                            b: fg.b as f32 / 255.0,
                            a: fg.a as f32 / 255.0,
                        }
                        .into();

                        line_spans.push(HighlightedSpan {
                            range: start..end,
                            color,
                            bold: style.font_style.contains(SyntectFontStyle::BOLD),
                            italic: style.font_style.contains(SyntectFontStyle::ITALIC),
                            underline: style.font_style.contains(SyntectFontStyle::UNDERLINE),
                        });
                    }
                    line_spans
                }
                Err(_) => Vec::new(),
            }
        };

        out_lines.push(HighlightedLine {
            text: stripped.to_string(),
            spans,
        });
    }

    HighlightedDocument {
        language,
        lines: out_lines,
    }
}

/// Performs case-insensitive search across all lines, preserving exact UTF-8 byte boundaries in each
/// original line (safe for both ASCII and multi-byte Unicode/CJK text).
pub(crate) fn find_search_matches(lines: &[String], query: &str) -> Vec<SearchMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    let query_lower = query.to_lowercase();
    if query_lower.is_empty() {
        return Vec::new();
    }

    let mut matches = Vec::new();
    let is_ascii_query = query.is_ascii();

    for (line_idx, line) in lines.iter().enumerate() {
        if line.is_empty() {
            continue;
        }
        if is_ascii_query && line.is_ascii() {
            let line_lower = line.to_ascii_lowercase();
            let q_len = query_lower.len();
            let mut cursor = 0usize;
            while cursor + q_len <= line_lower.len() {
                if let Some(rel) = line_lower[cursor..].find(&query_lower) {
                    let start = cursor + rel;
                    let end = start + q_len;
                    matches.push(SearchMatch {
                        line_idx,
                        start_byte: start,
                        end_byte: end,
                    });
                    cursor = end.max(start + 1);
                } else {
                    break;
                }
            }
        } else {
            // Map every lowered char byte position back to the exact original char byte range.
            let mut lowered = String::with_capacity(line.len());
            let mut lowered_byte_to_orig: Vec<(usize, usize)> = Vec::with_capacity(line.len());
            for (orig_start, ch) in line.char_indices() {
                let orig_end = orig_start + ch.len_utf8();
                for lc in ch.to_lowercase() {
                    let lc_len = lc.len_utf8();
                    lowered.push(lc);
                    for _ in 0..lc_len {
                        lowered_byte_to_orig.push((orig_start, orig_end));
                    }
                }
            }

            let q_len = query_lower.len();
            let mut cursor = 0usize;
            while cursor + q_len <= lowered.len() {
                if let Some(rel) = lowered[cursor..].find(&query_lower) {
                    let l_start = cursor + rel;
                    let l_end = l_start + q_len;
                    if l_end > l_start && l_end <= lowered_byte_to_orig.len() {
                        let orig_start = lowered_byte_to_orig[l_start].0;
                        let orig_end = lowered_byte_to_orig[l_end - 1].1;
                        if orig_start < orig_end
                            && line.is_char_boundary(orig_start)
                            && line.is_char_boundary(orig_end)
                        {
                            matches.push(SearchMatch {
                                line_idx,
                                start_byte: orig_start,
                                end_byte: orig_end,
                            });
                        }
                    }
                    cursor = l_end.max(l_start + 1);
                    while cursor < lowered.len() && !lowered.is_char_boundary(cursor) {
                        cursor += 1;
                    }
                } else {
                    break;
                }
            }
        }
    }

    matches
}

/// Merges syntax highlighting spans and search match ranges into strictly sorted, non-overlapping
/// GPUI `(Range<usize>, HighlightStyle)` runs guaranteed to sit on UTF-8 char boundaries.
pub(crate) fn build_line_highlights(
    line: &str,
    syntax_spans: &[HighlightedSpan],
    search_matches: &[(Range<usize>, bool)],
    palette: &ThemePalette,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let len = line.len();
    if len == 0 || (syntax_spans.is_empty() && search_matches.is_empty()) {
        return Vec::new();
    }

    let mut boundaries: Vec<usize> =
        Vec::with_capacity((syntax_spans.len() + search_matches.len()) * 2);
    for span in syntax_spans {
        let s = span.range.start.min(len);
        let e = span.range.end.min(len);
        if s < e && line.is_char_boundary(s) && line.is_char_boundary(e) {
            boundaries.push(s);
            boundaries.push(e);
        }
    }
    for (range, _) in search_matches {
        let s = range.start.min(len);
        let e = range.end.min(len);
        if s < e && line.is_char_boundary(s) && line.is_char_boundary(e) {
            boundaries.push(s);
            boundaries.push(e);
        }
    }

    boundaries.sort_unstable();
    boundaries.dedup();
    if boundaries.len() < 2 {
        return Vec::new();
    }

    let (match_bg, active_bg, active_fg): (Hsla, Hsla, Hsla) = if palette.is_dark {
        (
            rgba(0xe3b34144).into(),
            rgb(0xe3b341).into(),
            rgb(0x111318).into(),
        )
    } else {
        (
            rgba(0xfff199cc).into(),
            rgb(0xf59e0b).into(),
            rgb(0x111318).into(),
        )
    };

    let mut out = Vec::with_capacity(boundaries.len());
    for pair in boundaries.windows(2) {
        let seg_start = pair[0];
        let seg_end = pair[1];
        if seg_start >= seg_end {
            continue;
        }

        let syntax = syntax_spans
            .iter()
            .find(|s| s.range.start <= seg_start && s.range.end >= seg_end);
        let matched = search_matches
            .iter()
            .find(|(r, _)| r.start <= seg_start && r.end >= seg_end);

        if syntax.is_none() && matched.is_none() {
            continue;
        }

        let mut style = HighlightStyle::default();
        if let Some(s) = syntax {
            style.color = Some(s.color);
            if s.bold {
                style.font_weight = Some(FontWeight::BOLD);
            }
            if s.italic {
                style.font_style = Some(FontStyle::Italic);
            }
            if s.underline {
                style.underline = Some(UnderlineStyle {
                    thickness: px(1.0),
                    color: Some(s.color),
                    wavy: false,
                });
            }
        }
        if let Some((_, is_active)) = matched {
            if *is_active {
                style.background_color = Some(active_bg);
                style.color = Some(active_fg);
                style.font_weight = Some(FontWeight::BOLD);
            } else {
                style.background_color = Some(match_bg);
            }
        }

        out.push((seg_start..seg_end, style));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_byte_size_covers_units() {
        assert_eq!(format_byte_size(0), "0 B");
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(200 * 1024), "200.0 KB");
        assert_eq!(format_byte_size(2 * 1024 * 1024), "2.0 MB");
        assert_eq!(format_byte_size(1_500_000_000), "1.40 GB");
    }

    #[test]
    fn search_matches_case_insensitive_ascii_and_unicode() {
        let lines = vec![
            "fn HelloWorld() { let hello = \"HELLO\"; }".to_string(),
            "中文日志: Error 发生于 Line 2 (error)".to_string(),
            "no match here".to_string(),
        ];

        let hits = find_search_matches(&lines, "hello");
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].line_idx, 0);
        assert_eq!(&lines[0][hits[0].start_byte..hits[0].end_byte], "Hello");
        assert_eq!(&lines[0][hits[1].start_byte..hits[1].end_byte], "hello");
        assert_eq!(&lines[0][hits[2].start_byte..hits[2].end_byte], "HELLO");

        let unicode_hits = find_search_matches(&lines, "ERROR");
        assert_eq!(unicode_hits.len(), 2);
        assert_eq!(unicode_hits[0].line_idx, 1);
        assert_eq!(
            &lines[1][unicode_hits[0].start_byte..unicode_hits[0].end_byte],
            "Error"
        );
        assert_eq!(
            &lines[1][unicode_hits[1].start_byte..unicode_hits[1].end_byte],
            "error"
        );

        let cjk_hits = find_search_matches(&lines, "中文日志");
        assert_eq!(cjk_hits.len(), 1);
        assert_eq!(
            &lines[1][cjk_hits[0].start_byte..cjk_hits[0].end_byte],
            "中文日志"
        );
    }

    #[test]
    fn highlight_code_lines_produces_spans_for_common_languages() {
        let rust_code = "fn main() {\n    let x = 42;\n    println!(\"{x}\");\n}\n";
        let doc = highlight_code_lines(rust_code, "src/main.rs", true);
        assert_eq!(doc.language, "Rust");
        assert_eq!(doc.lines.len(), 4);
        assert!(!doc.lines[0].spans.is_empty());

        let py_doc = highlight_code_lines("def greet(name):\n    return f'hi {name}'\n", "app.py", false);
        assert_eq!(py_doc.language, "Python");
        assert_eq!(py_doc.lines.len(), 2);

        let dockerfile_doc = highlight_code_lines("FROM rust:1.85\nRUN cargo build\n", "Dockerfile", true);
        assert_eq!(dockerfile_doc.language, "Dockerfile");

        let makefile_doc = highlight_code_lines("all:\n\tcargo test\n", "Makefile", true);
        assert_eq!(makefile_doc.language, "Makefile");
    }

    #[test]
    fn merged_highlights_are_strictly_sorted_and_non_overlapping() {
        let line = "let alpha = beta_alpha;";
        let palette = ThemePalette::dark();
        let doc = highlight_code_lines(line, "test.rs", true);
        let syntax_spans = &doc.lines[0].spans;
        let matches = find_search_matches(&[line.to_string()], "alpha");
        let match_ranges: Vec<(Range<usize>, bool)> = matches
            .iter()
            .enumerate()
            .map(|(i, m)| (m.start_byte..m.end_byte, i == 0))
            .collect();

        let merged = build_line_highlights(line, syntax_spans, &match_ranges, &palette);
        assert!(!merged.is_empty());
        let mut prev_end = 0usize;
        for (range, _) in &merged {
            assert!(range.start >= prev_end, "ranges overlapped or unsorted");
            assert!(range.start < range.end);
            assert!(line.is_char_boundary(range.start));
            assert!(line.is_char_boundary(range.end));
            prev_end = range.end;
        }
    }

    #[test]
    fn truncation_banner_uses_actual_loaded_preview_size() {
        assert_eq!(
            format_truncation_banner_message(128 * 1024 * 1024, 200 * 1024),
            "文件较大（128.0 MB），当前仅预览前 200.0 KB"
        );
        assert_eq!(
            format_truncation_banner_message(10 * 1024 * 1024, 512 * 1024),
            "文件较大（10.0 MB），当前仅预览前 512.0 KB"
        );
    }
}
