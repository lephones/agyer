use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agyer_core::backend::HostBackend;
use agyer_core::fs_guard::{is_protected_agy_internal_path, FileContent};
use agyer_core::hyperlink::{
    parse_osc8_uri, resolve_file_path, split_path_and_location, HyperlinkTarget,
};
use gpui::{
    div, img, px, rgb, rgba, uniform_list, AnyElement, App, AppContext, ClipboardItem, Context,
    CursorStyle,
    Entity, FocusHandle, Focusable, FontStyle, FontWeight, HighlightStyle, Hsla,
    InteractiveElement, InteractiveText, IntoElement, KeyDownEvent, ListHorizontalSizingBehavior,
    MouseButton, ObjectFit, ParentElement, Render, RenderImage, ScrollHandle, ScrollStrategy,
    SharedString, StatefulInteractiveElement, StrikethroughStyle, Styled, StyledImage, StyledText,
    Subscription, Timer, UnderlineStyle, UniformListScrollHandle, Window,
};
use gpui_component::input::{Input, InputEvent, InputState};
use pulldown_cmark::{
    Alignment as CmarkAlignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options,
    Parser, Tag, TagEnd,
};

use crate::app_types::{
    AppGlobals, FindInActiveView, MarkdownViewMode, OpenFileCallback, OpenFileRequest,
    OpenUrlCallback, SaveActiveFile, TokioRuntimeGlobal,
};
use crate::code_viewer::{
    build_line_highlights, find_search_matches, format_byte_size, format_truncation_banner_message,
    highlight_code_lines, split_lines_lossless, HighlightedLine, SearchMatch,
    ViewerActionCallback, ViewerSaveCallback,
};
use crate::image_viewer::{decode_image_bytes, split_path_breadcrumb, SvgRasterizer};
use crate::theme::ThemePalette;

const MAX_INLINE_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MdAlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl MdAlertKind {
    fn from_cmark(kind: BlockQuoteKind) -> Self {
        match kind {
            BlockQuoteKind::Note => Self::Note,
            BlockQuoteKind::Tip => Self::Tip,
            BlockQuoteKind::Important => Self::Important,
            BlockQuoteKind::Warning => Self::Warning,
            BlockQuoteKind::Caution => Self::Caution,
        }
    }

    fn from_marker(token: &str) -> Option<Self> {
        match token.to_ascii_uppercase().as_str() {
            "[!NOTE]" => Some(Self::Note),
            "[!TIP]" => Some(Self::Tip),
            "[!IMPORTANT]" => Some(Self::Important),
            "[!WARNING]" => Some(Self::Warning),
            "[!CAUTION]" => Some(Self::Caution),
            _ => None,
        }
    }

    fn label_and_icon(self) -> (&'static str, &'static str) {
        match self {
            Self::Note => ("Note", "ℹ"),
            Self::Tip => ("Tip", "✦"),
            Self::Important => ("Important", "◆"),
            Self::Warning => ("Warning", "▲"),
            Self::Caution => ("Caution", "⛔"),
        }
    }

    fn colors(self, is_dark: bool) -> (Hsla, Hsla) {
        if is_dark {
            match self {
                Self::Note => (rgb(0x58a6ff).into(), rgba(0x58a6ff1a).into()),
                Self::Tip => (rgb(0x3fb950).into(), rgba(0x3fb9501a).into()),
                Self::Important => (rgb(0xa371f7).into(), rgba(0xa371f71a).into()),
                Self::Warning => (rgb(0xd29922).into(), rgba(0xd299221f).into()),
                Self::Caution => (rgb(0xf85149).into(), rgba(0xf851491f).into()),
            }
        } else {
            match self {
                Self::Note => (rgb(0x0969da).into(), rgba(0x0969da14).into()),
                Self::Tip => (rgb(0x1a7f37).into(), rgba(0x1a7f3714).into()),
                Self::Important => (rgb(0x8250df).into(), rgba(0x8250df14).into()),
                Self::Warning => (rgb(0x9a6700).into(), rgba(0x9a670016).into()),
                Self::Caution => (rgb(0xcf222e).into(), rgba(0xcf222e16).into()),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MdAlignment {
    None,
    Left,
    Center,
    Right,
}

impl From<CmarkAlignment> for MdAlignment {
    fn from(value: CmarkAlignment) -> Self {
        match value {
            CmarkAlignment::None => Self::None,
            CmarkAlignment::Left => Self::Left,
            CmarkAlignment::Center => Self::Center,
            CmarkAlignment::Right => Self::Right,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MdInline {
    Text(String),
    Strong(Vec<MdInline>),
    Emphasis(Vec<MdInline>),
    Strikethrough(Vec<MdInline>),
    Code(String),
    Link {
        dest: String,
        title: String,
        children: Vec<MdInline>,
    },
    Image {
        src: String,
        alt: String,
    },
    SoftBreak,
    HardBreak,
    FootnoteRef(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MdListItem {
    pub checked: Option<bool>,
    pub blocks: Vec<MdBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MdTable {
    pub alignments: Vec<MdAlignment>,
    pub headers: Vec<Vec<MdInline>>,
    pub rows: Vec<Vec<Vec<MdInline>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MdBlock {
    Heading {
        level: u8,
        inlines: Vec<MdInline>,
    },
    Paragraph(Vec<MdInline>),
    BlockQuote {
        alert: Option<MdAlertKind>,
        blocks: Vec<MdBlock>,
    },
    CodeBlock {
        block_id: usize,
        lang: Option<String>,
        is_mermaid: bool,
        code: String,
    },
    List {
        ordered_start: Option<u64>,
        items: Vec<MdListItem>,
    },
    Table(MdTable),
    ThematicBreak,
    Image {
        src: String,
        alt: String,
    },
    FootnoteDefinition {
        label: String,
        blocks: Vec<MdBlock>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MarkdownLinkAction {
    OpenUrl(String),
    OpenFile(OpenFileRequest),
    IgnoreAnchor,
}

#[derive(Debug, Clone)]
enum MdLoadState {
    Loading,
    Ready,
    Error(String),
}

#[derive(Clone)]
enum MdImageState {
    Loading,
    Loaded {
        image: Arc<RenderImage>,
        width: u32,
        height: u32,
    },
    SvgFallback {
        width: Option<u32>,
        height: Option<u32>,
        byte_len: usize,
    },
    RemoteUrl(String),
    Failed(String),
}

struct ParsedMarkdownData {
    blocks: Vec<MdBlock>,
    code_highlights: HashMap<usize, Vec<HighlightedLine>>,
}

/// Two-mode Markdown / HTML viewer (`Preview` side-by-side split / `Source` only).
pub struct MarkdownViewerView {
    path: String,
    source: String,
    saved_source: String,
    is_dirty: bool,
    saving: bool,
    editor_state: Option<Entity<InputState>>,
    editor_subscription: Option<Subscription>,
    editor_needs_sync: bool,
    suppress_editor_change: bool,
    source_lines: Arc<Vec<String>>,
    parsed_blocks: Arc<Vec<MdBlock>>,
    code_highlights: Arc<HashMap<usize, Vec<HighlightedLine>>>,
    image_cache: HashMap<String, MdImageState>,
    copied_code_block: Option<(usize, u64)>,
    copy_generation: u64,
    parse_generation: u64,
    image_generation: u64,
    load_state: MdLoadState,
    has_loaded_once: bool,
    loaded_path: Option<String>,
    loaded_bytes: u64,
    total_size_bytes: u64,
    truncated: bool,
    mode: MarkdownViewMode,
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
    home_dir: Option<String>,
    palette: ThemePalette,
    backend: Option<Arc<dyn HostBackend>>,
    preview_scroll_handle: ScrollHandle,
    source_scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    search_focus_handle: FocusHandle,
    on_open_file: Option<OpenFileCallback>,
    on_open_url: Option<OpenUrlCallback>,
    on_reload: Option<ViewerActionCallback>,
    on_load_full: Option<ViewerActionCallback>,
    on_save: Option<ViewerSaveCallback>,
}

impl MarkdownViewerView {
    pub fn new(
        path: impl Into<String>,
        palette: ThemePalette,
        backend: Option<Arc<dyn HostBackend>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (mono_font_family, font_size, line_height_multiplier) = cx
            .try_global::<AppGlobals>()
            .map(|g| {
                (
                    SharedString::from(g.config.terminal.font_family.clone()),
                    g.config.terminal.font_size.clamp(10.0, 24.0),
                    g.config.terminal.line_height.clamp(1.0, 2.5),
                )
            })
            .unwrap_or_else(|| (SharedString::from("Menlo"), 13.0, 1.45));

        let default_home = dirs::home_dir().and_then(|p| p.to_str().map(str::to_string));

        Self {
            path: path.into(),
            source: String::new(),
            saved_source: String::new(),
            is_dirty: false,
            saving: false,
            editor_state: None,
            editor_subscription: None,
            editor_needs_sync: false,
            suppress_editor_change: false,
            source_lines: Arc::new(Vec::new()),
            parsed_blocks: Arc::new(Vec::new()),
            code_highlights: Arc::new(HashMap::new()),
            image_cache: HashMap::new(),
            copied_code_block: None,
            copy_generation: 0,
            parse_generation: 0,
            image_generation: 0,
            load_state: MdLoadState::Loading,
            has_loaded_once: false,
            loaded_path: None,
            loaded_bytes: 0,
            total_size_bytes: 0,
            truncated: false,
            mode: MarkdownViewMode::Preview,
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
            home_dir: default_home,
            palette,
            backend,
            preview_scroll_handle: ScrollHandle::new(),
            source_scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            search_focus_handle: cx.focus_handle(),
            on_open_file: None,
            on_open_url: None,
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
    pub fn mode(&self) -> MarkdownViewMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: MarkdownViewMode, cx: &mut Context<Self>) {
        self.mode = mode;
        if let Some(target) = self.target_line_start {
            if !self.source_lines.is_empty() {
                let idx = target.saturating_sub(1).min(self.source_lines.len() - 1);
                self.source_scroll_handle
                    .scroll_to_item_strict(idx, ScrollStrategy::Center);
            }
        }
        cx.notify();
    }

    pub fn set_font_config(
        &mut self,
        font_family: impl Into<String>,
        font_size: f32,
        line_height_multiplier: f32,
        cx: &mut Context<Self>,
    ) {
        self.mono_font_family = SharedString::from(font_family.into());
        self.font_size = font_size.clamp(10.0, 24.0);
        self.line_height_multiplier = line_height_multiplier.clamp(1.0, 2.5);
        cx.notify();
    }

    pub fn set_palette(&mut self, palette: ThemePalette, cx: &mut Context<Self>) {
        let theme_changed = self.palette.is_dark != palette.is_dark;
        self.palette = palette;
        if theme_changed && matches!(self.load_state, MdLoadState::Ready) {
            self.schedule_parse_and_highlight(cx);
        }
        cx.notify();
    }

    #[allow(dead_code)]
    pub fn set_backend(&mut self, backend: Option<Arc<dyn HostBackend>>) {
        self.backend = backend;
    }

    pub fn set_home_dir(&mut self, home_dir: Option<String>) {
        self.home_dir = home_dir;
    }

    pub fn set_loading(&mut self, cx: &mut Context<Self>) {
        self.parse_generation = self.parse_generation.wrapping_add(1);
        self.image_cache.clear();
        self.loaded_bytes = 0;
        self.load_state = MdLoadState::Loading;
        cx.notify();
    }

    pub fn set_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.parse_generation = self.parse_generation.wrapping_add(1);
        self.loaded_bytes = 0;
        self.load_state = MdLoadState::Error(message.into());
        cx.notify();
    }

    pub fn set_content(&mut self, file: FileContent, cx: &mut Context<Self>) {
        self.loaded_bytes = file.bytes.len() as u64;
        let text = String::from_utf8_lossy(&file.bytes).into_owned();
        let is_same_file_reload =
            self.has_loaded_once && self.loaded_path.as_deref() == Some(file.path.as_str());
        if !file.path.is_empty() {
            self.path = file.path.clone();
            self.loaded_path = Some(file.path.clone());
        } else {
            self.loaded_path = Some(self.path.clone());
        }
        self.has_loaded_once = true;
        self.saved_source = text.clone();
        self.source = text;
        self.is_dirty = false;
        self.saving = false;
        self.editor_needs_sync = true;
        self.source_lines = Arc::new(split_lines_lossless(&self.source));
        self.total_size_bytes = file.total_size_bytes;
        self.truncated = file.truncated;
        self.load_state = MdLoadState::Ready;

        if !is_same_file_reload {
            self.image_cache.clear();
        } else {
            self.image_cache
                .retain(|_, state| !matches!(state, MdImageState::Failed(_)));
        }

        if !self.search_query.is_empty() {
            self.search_matches = find_search_matches(&self.source_lines, &self.search_query);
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

        if let Some(target_one_based) = self.pending_jump_to_line.take() {
            if !self.source_lines.is_empty() {
                let idx = target_one_based
                    .saturating_sub(1)
                    .min(self.source_lines.len() - 1);
                self.source_scroll_handle
                    .scroll_to_item_strict(idx, ScrollStrategy::Center);
            }
        }

        self.schedule_parse_and_highlight(cx);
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
            if !self.source_lines.is_empty() {
                let idx = one_based.saturating_sub(1).min(self.source_lines.len() - 1);
                self.source_scroll_handle
                    .scroll_to_item_strict(idx, ScrollStrategy::Center);
                self.pending_jump_to_line = None;
            } else {
                self.pending_jump_to_line = Some(one_based);
            }
        }
        cx.notify();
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

    pub fn set_on_open_file(&mut self, cb: OpenFileCallback) {
        self.on_open_file = Some(cb);
    }

    pub fn set_on_open_url(&mut self, cb: OpenUrlCallback) {
        self.on_open_url = Some(cb);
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

    pub fn is_dirty(&self) -> bool {
        self.is_dirty
    }

    pub fn is_read_only_internal(&self) -> bool {
        is_protected_agy_internal_path(&self.path, self.home_dir.as_deref())
    }

    pub fn can_edit(&self) -> bool {
        matches!(self.load_state, MdLoadState::Ready)
            && !self.truncated
            && !self.is_read_only_internal()
    }

    pub fn trigger_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_edit() || self.saving {
            return;
        }
        if let Some(cb) = self.on_save.clone() {
            self.saving = true;
            let content = self.source.clone();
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
        self.saved_source = saved_text;
        self.total_size_bytes = total_size_bytes;
        self.loaded_bytes = total_size_bytes;
        self.is_dirty = self.source != self.saved_source;
        cx.notify();
    }

    pub fn mark_save_failed(&mut self, cx: &mut Context<Self>) {
        self.saving = false;
        cx.notify();
    }

    fn ensure_editor_synced(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.load_state, MdLoadState::Ready) || self.truncated {
            return;
        }
        if self.editor_state.is_none() {
            let state = cx.new(|cx| {
                InputState::new(window, cx)
                    .code_editor("plain")
                    .line_number(true)
                    .soft_wrap(true)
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
            if let Some(state) = self.editor_state.clone() {
                let text = self.source.clone();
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
        if next == self.source {
            return;
        }
        self.source = next;
        self.source_lines = Arc::new(split_lines_lossless(&self.source));
        self.is_dirty = self.source != self.saved_source;
        if !self.search_query.is_empty() {
            self.search_matches = find_search_matches(&self.source_lines, &self.search_query);
            if self.search_matches.is_empty() {
                self.active_match_idx = None;
            } else {
                let prev = self.active_match_idx.unwrap_or(0);
                self.active_match_idx = Some(prev.min(self.search_matches.len() - 1));
            }
        }
        self.schedule_parse_and_highlight(cx);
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
        self.search_matches = find_search_matches(&self.source_lines, &self.search_query);
        if self.search_matches.is_empty() {
            self.active_match_idx = None;
        } else {
            self.active_match_idx = Some(0);
            if scroll_to_first {
                let line_idx = self.search_matches[0].line_idx;
                self.source_scroll_handle
                    .scroll_to_item_strict(line_idx, ScrollStrategy::Center);
            }
        }
    }

    fn next_match(&mut self, cx: &mut Context<Self>) {
        if self.search_matches.is_empty() {
            return;
        }
        let next = match self.active_match_idx {
            Some(idx) => (idx + 1) % self.search_matches.len(),
            None => 0,
        };
        self.active_match_idx = Some(next);
        let line_idx = self.search_matches[next].line_idx;
        self.source_scroll_handle
            .scroll_to_item_strict(line_idx, ScrollStrategy::Center);
        cx.notify();
    }

    fn prev_match(&mut self, cx: &mut Context<Self>) {
        if self.search_matches.is_empty() {
            return;
        }
        let prev = match self.active_match_idx {
            Some(0) | None => self.search_matches.len() - 1,
            Some(idx) => idx - 1,
        };
        self.active_match_idx = Some(prev);
        let line_idx = self.search_matches[prev].line_idx;
        self.source_scroll_handle
            .scroll_to_item_strict(line_idx, ScrollStrategy::Center);
        cx.notify();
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

    fn schedule_parse_and_highlight(&mut self, cx: &mut Context<Self>) {
        self.parse_generation = self.parse_generation.wrapping_add(1);
        let gen = self.parse_generation;
        let source = self.source.clone();
        let is_html = is_html_path(&self.path);
        let is_dark = self.palette.is_dark;

        let tokio_handle = cx
            .try_global::<TokioRuntimeGlobal>()
            .map(|g| g.handle.clone());

        cx.spawn(async move |weak, cx| {
            let parsed = if let Some(handle) = tokio_handle {
                handle
                    .spawn_blocking(move || parse_and_highlight_document(&source, is_html, is_dark))
                    .await
                    .ok()
            } else {
                Some(
                    cx.background_executor()
                        .spawn(async move { parse_and_highlight_document(&source, is_html, is_dark) })
                        .await,
                )
            };

            let Some(parsed) = parsed else {
                return;
            };

            let _ = weak.update(cx, |this, cx| {
                if this.parse_generation != gen {
                    return;
                }
                this.parsed_blocks = Arc::new(parsed.blocks);
                this.code_highlights = Arc::new(parsed.code_highlights);
                this.ensure_images_loaded(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn ensure_images_loaded(&mut self, cx: &mut Context<Self>) {
        let mut raw_sources = Vec::new();
        collect_image_sources(&self.parsed_blocks, &mut raw_sources);
        if raw_sources.is_empty() {
            return;
        }

        let mut unique = HashSet::new();
        let md_path = self.path.clone();
        let home_dir = self.home_dir.clone();
        let backend = self.backend.clone();
        let tokio_handle = cx
            .try_global::<TokioRuntimeGlobal>()
            .map(|g| g.handle.clone());

        self.image_generation = self.image_generation.wrapping_add(1);
        let img_gen = self.image_generation;

        for raw_src in raw_sources {
            if !unique.insert(raw_src.clone()) {
                continue;
            }
            if self.image_cache.contains_key(&raw_src) {
                continue;
            }

            let trimmed = raw_src.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                self.image_cache
                    .insert(raw_src.clone(), MdImageState::RemoteUrl(trimmed.to_string()));
                continue;
            }

            let resolved = resolve_markdown_image_path(trimmed, &md_path, home_dir.as_deref());
            self.image_cache
                .insert(raw_src.clone(), MdImageState::Loading);

            let svg_renderer = cx.svg_renderer();
            let rasterizer: SvgRasterizer = Box::new(move |svg_bytes: &[u8]| {
                let gpui_img =
                    gpui::Image::from_bytes(gpui::ImageFormat::Svg, svg_bytes.to_vec());
                gpui_img
                    .to_image_data(svg_renderer)
                    .map_err(|e| e.to_string())
            });

            let backend_cloned = backend.clone();
            let tokio_cloned = tokio_handle.clone();
            let cache_key = raw_src.clone();

            cx.spawn(async move |weak, cx| {
                let bytes_result: Result<Vec<u8>, String> =
                    if let (Some(backend), Some(handle)) = (backend_cloned.clone(), tokio_cloned.clone()) {
                        let resolved_for_io = resolved.clone();
                        match handle
                            .spawn(async move {
                                backend
                                    .read_file_bytes(&resolved_for_io, Some(MAX_INLINE_IMAGE_BYTES))
                                    .await
                                    .map(|fc| fc.bytes)
                                    .map_err(|e| e.to_string())
                            })
                            .await
                        {
                            Ok(r) => r,
                            Err(err) => Err(format!("读取任务中止: {err}")),
                        }
                    } else {
                        let resolved_for_io = resolved.clone();
                        cx.background_executor()
                            .spawn(async move {
                                std::fs::read(&resolved_for_io)
                                    .map_err(|e| format!("无法读取图片 {resolved_for_io}: {e}"))
                            })
                            .await
                    };

                let next_state = match bytes_result {
                    Ok(bytes) => {
                        let byte_len = bytes.len();
                        let decoded_res = if let Some(handle) = tokio_cloned {
                            let resolved_for_decode = resolved.clone();
                            match handle
                                .spawn_blocking(move || {
                                    decode_image_bytes(
                                        &resolved_for_decode,
                                        &bytes,
                                        Some(rasterizer),
                                    )
                                })
                                .await
                            {
                                Ok(r) => r,
                                Err(err) => Err(format!("解码任务中止: {err}")),
                            }
                        } else {
                            let resolved_for_decode = resolved.clone();
                            cx.background_executor()
                                .spawn(async move {
                                    decode_image_bytes(
                                        &resolved_for_decode,
                                        &bytes,
                                        Some(rasterizer),
                                    )
                                })
                                .await
                        };

                        match decoded_res {
                            Ok(decoded) => {
                                if let Some(render_img) = decoded.render_image {
                                    let w = decoded
                                        .width
                                        .unwrap_or_else(|| render_img.size(0).width.0.max(1) as u32);
                                    let h = decoded
                                        .height
                                        .unwrap_or_else(|| render_img.size(0).height.0.max(1) as u32);
                                    MdImageState::Loaded {
                                        image: render_img,
                                        width: w,
                                        height: h,
                                    }
                                } else {
                                    MdImageState::SvgFallback {
                                        width: decoded.width,
                                        height: decoded.height,
                                        byte_len,
                                    }
                                }
                            }
                            Err(err) => MdImageState::Failed(err),
                        }
                    }
                    Err(err) => MdImageState::Failed(err),
                };

                let _ = weak.update(cx, |this, cx| {
                    if this.image_generation != img_gen {
                        return;
                    }
                    this.image_cache.insert(cache_key, next_state);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn copy_code_block(&mut self, block_id: usize, code: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(code));
        self.copy_generation = self.copy_generation.wrapping_add(1);
        let gen = self.copy_generation;
        self.copied_code_block = Some((block_id, gen));
        cx.notify();

        cx.spawn(async move |weak, cx| {
            Timer::after(Duration::from_secs(2)).await;
            let _ = weak.update(cx, |this, cx| {
                if this.copied_code_block == Some((block_id, gen)) {
                    this.copied_code_block = None;
                    cx.notify();
                }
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
            out.push((m.start_byte..m.end_byte, self.active_match_idx == Some(global_idx)));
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
                    .id("md-line-jump-badge")
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(palette.accent_soft_bg)
                    .text_xs()
                    .text_color(palette.accent)
                    .flex_shrink_0()
                    .cursor(CursorStyle::PointingHand)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            if let Some(line) = this.target_line_start {
                                this.jump_to_line(Some(line), this.target_line_end, cx);
                            }
                        }),
                    )
                    .child(badge),
            );
        }

        let segmented = div()
            .flex()
            .items_center()
            .p(px(2.0))
            .rounded(px(6.0))
            .bg(palette.surface_bg)
            .border_1()
            .border_color(palette.border_subtle)
            .gap(px(2.0))
            .flex_shrink_0()
            .child(self.mode_pill("md-mode-preview", "预览", MarkdownViewMode::Preview, cx))
            .child(self.mode_pill("md-mode-source", "源码", MarkdownViewMode::Source, cx));

        let search_active = self.search_open;
        let reload_cb = self.on_reload.clone();
        let can_edit = self.can_edit();
        let is_dirty = self.is_dirty;
        let is_saving = self.saving;

        let mut right = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .flex_shrink_0()
            .child(
                div()
                    .text_xs()
                    .text_color(palette.text_muted)
                    .child(format_byte_size(self.total_size_bytes)),
            );

        if can_edit {
            right = right.child(
                div()
                    .id("md-save-btn")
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

        let right = right
            .child(segmented)
            .child(
                div()
                    .id("md-search-toggle-btn")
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
            )
            .child(
                div()
                    .id("md-reload-btn")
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

    fn mode_pill(
        &self,
        id: &'static str,
        label: &'static str,
        target: MarkdownViewMode,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let is_active = self.mode == target;
        div()
            .id(id)
            .px(px(9.0))
            .py(px(2.5))
            .rounded(px(4.0))
            .bg(if is_active {
                palette.surface_active_bg
            } else {
                rgba(0x00000000).into()
            })
            .hover(move |s| {
                if is_active {
                    s
                } else {
                    s.bg(palette.surface_hover_bg)
                }
            })
            .cursor(CursorStyle::PointingHand)
            .text_xs()
            .text_color(if is_active {
                palette.text_primary
            } else {
                palette.text_secondary
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.set_mode(target, cx);
                }),
            )
            .child(label)
    }

    fn render_truncation_banner(&self) -> impl IntoElement {
        let palette = self.palette;
        let on_load_full = self.on_load_full.clone();
        let message = format_truncation_banner_message(self.total_size_bytes, self.loaded_bytes);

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
                    .id("md-load-full-btn")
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
                .child("在源码中查找... (Enter 下一个, Shift+Enter 上一个, Esc 关闭)")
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

        let bar = div()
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
                    .id("md-search-input")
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
                    .id("md-search-prev")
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
                    .id("md-search-next")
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
            );

        bar.child(
            div()
                .id("md-search-close")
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

    fn render_source_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        if !self.truncated {
            if let Some(editor) = &self.editor_state {
                let read_only = !self.can_edit();
                return div()
                    .flex_1()
                    .size_full()
                    .min_h(px(0.0))
                    .bg(palette.window_bg)
                    .font_family(self.mono_font_family.clone())
                    .text_size(px(self.font_size))
                    .text_color(palette.text_primary)
                    .child(
                        Input::new(editor)
                            .disabled(read_only)
                            .h_full()
                            .appearance(false)
                            .bordered(false)
                            .focus_bordered(false),
                    )
                    .into_any_element();
            }
        }

        let line_count = self.source_lines.len();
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
                        .child("（空 Markdown 文件）"),
                )
                .into_any_element();
        }

        let digits = line_count.to_string().len().max(4);
        let gutter_width = (digits as f32) * (self.font_size * 0.64) + 22.0;
        let row_height = (self.font_size * self.line_height_multiplier)
            .ceil()
            .max(18.0);
        let font_family = self.mono_font_family.clone();
        let font_size = self.font_size;

        uniform_list(
            "md-source-virtual-lines",
            line_count,
            cx.processor(move |this, range: Range<usize>, _window, _cx| {
                let palette = this.palette;
                let mut rows: Vec<AnyElement> = Vec::with_capacity(range.len());

                for line_idx in range {
                    let one_based = line_idx + 1;
                    let line_text = this
                        .source_lines
                        .get(line_idx)
                        .map(String::as_str)
                        .unwrap_or("");
                    let is_targeted = this.is_line_targeted(one_based);
                    let line_matches = this.matches_for_line(line_idx);

                    let display_text = if line_text.is_empty() {
                        " ".to_string()
                    } else {
                        line_text.to_string()
                    };
                    let highlights = if line_text.is_empty() {
                        Vec::new()
                    } else {
                        build_line_highlights(line_text, &[], &line_matches, &palette)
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
                                .pr(px(10.0))
                                .pl(px(4.0))
                                .flex()
                                .justify_end()
                                .text_color(if is_targeted {
                                    palette.accent
                                } else {
                                    palette.text_muted
                                })
                                .child(one_based.to_string()),
                        );

                    let row = div()
                        .h(px(row_height))
                        .min_w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .bg(if is_targeted {
                            palette.accent_soft_bg
                        } else {
                            palette.window_bg
                        })
                        .font_family(font_family.clone())
                        .text_size(px(font_size))
                        .line_height(px(row_height))
                        .whitespace_nowrap()
                        .child(gutter)
                        .child(
                            div()
                                .pl(px(12.0))
                                .pr(px(24.0))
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
        .track_scroll(self.source_scroll_handle.clone())
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .flex_1()
        .size_full()
        .bg(palette.window_bg)
        .into_any_element()
    }

    fn render_preview_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let blocks = self.parsed_blocks.clone();
        let mut next_uid = 0usize;

        let mut content = div()
            .w_full()
            .px(px(24.0))
            .py(px(20.0))
            .flex()
            .flex_col()
            .gap(px(12.0));

        if blocks.is_empty() {
            let is_html = is_html_path(&self.path);
            content = content.child(
                div()
                    .text_sm()
                    .text_color(palette.text_muted)
                    .child(if self.source.trim().is_empty() {
                        if is_html {
                            "（空 HTML 文档）"
                        } else {
                            "（空 Markdown 文档）"
                        }
                    } else if is_html {
                        "正在解析 HTML..."
                    } else {
                        "正在解析 Markdown..."
                    }),
            );
        } else {
            for block in blocks.iter() {
                content = content.child(self.render_block(block, 0, &mut next_uid, cx));
            }
        }

        div()
            .id("md-preview-scroll")
            .flex_1()
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.preview_scroll_handle)
            .bg(palette.window_bg)
            .child(content)
            .into_any_element()
    }

    fn render_block(
        &self,
        block: &MdBlock,
        depth: usize,
        next_uid: &mut usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        match block {
            MdBlock::Heading { level, inlines } => {
                let (size_px, mt_px, pb_px, show_rule) = match level {
                    1 => (24.0, 10.0, 6.0, true),
                    2 => (20.0, 10.0, 5.0, true),
                    3 => (17.0, 8.0, 2.0, false),
                    4 => (15.0, 6.0, 0.0, false),
                    5 => (14.0, 4.0, 0.0, false),
                    _ => (13.0, 4.0, 0.0, false),
                };
                let color = if *level >= 6 {
                    palette.text_secondary
                } else {
                    palette.text_primary
                };

                let mut el = div()
                    .w_full()
                    .mt(px(mt_px))
                    .pb(px(pb_px))
                    .text_size(px(size_px))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(color)
                    .child(self.render_inlines_with_images(inlines, next_uid, cx));

                if show_rule {
                    el = el.border_b_1().border_color(palette.border_subtle);
                }
                el.into_any_element()
            }
            MdBlock::Paragraph(inlines) => div()
                .w_full()
                .text_size(px(self.font_size))
                .line_height(px((self.font_size * 1.6).round()))
                .text_color(palette.text_primary)
                .child(self.render_inlines_with_images(inlines, next_uid, cx))
                .into_any_element(),
            MdBlock::BlockQuote { alert, blocks } => {
                if let Some(kind) = alert {
                    let (accent_color, tint_bg) = kind.colors(palette.is_dark);
                    let (label, icon) = kind.label_and_icon();
                    let mut body = div()
                        .flex_1()
                        .min_w(px(0.0))
                        .px(px(14.0))
                        .py(px(11.0))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(accent_color)
                                .child(format!("{icon} {label}")),
                        );
                    for child in blocks {
                        body = body.child(self.render_block(child, depth + 1, next_uid, cx));
                    }
                    div()
                        .w_full()
                        .rounded(px(8.0))
                        .bg(tint_bg)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .overflow_hidden()
                        .flex()
                        .flex_row()
                        .child(div().w(px(4.0)).flex_shrink_0().bg(accent_color))
                        .child(body)
                        .into_any_element()
                } else {
                    let mut quote = div()
                        .w_full()
                        .pl(px(14.0))
                        .py(px(4.0))
                        .border_l_3()
                        .border_color(palette.border)
                        .text_color(palette.text_secondary)
                        .flex()
                        .flex_col()
                        .gap(px(8.0));
                    for child in blocks {
                        quote = quote.child(self.render_block(child, depth + 1, next_uid, cx));
                    }
                    quote.into_any_element()
                }
            }
            MdBlock::CodeBlock {
                block_id,
                lang,
                is_mermaid,
                code,
            } => self.render_code_block(*block_id, lang.as_deref(), *is_mermaid, code, cx),
            MdBlock::List {
                ordered_start,
                items,
            } => {
                let mut list = div()
                    .w_full()
                    .pl(px(if depth == 0 { 4.0 } else { 14.0 }))
                    .flex()
                    .flex_col()
                    .gap(px(6.0));

                for (idx, item) in items.iter().enumerate() {
                    let marker: AnyElement = if let Some(checked) = item.checked {
                        div()
                            .w(px(15.0))
                            .h(px(15.0))
                            .mt(px(4.0))
                            .flex_shrink_0()
                            .rounded(px(3.5))
                            .bg(if checked {
                                palette.accent
                            } else {
                                palette.window_bg
                            })
                            .border_1()
                            .border_color(if checked {
                                palette.accent
                            } else {
                                palette.border
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(gpui::rems(0.75))
                            .text_color(rgb(0xffffff))
                            .child(if checked { "✓" } else { "" })
                            .into_any_element()
                    } else if let Some(start) = ordered_start {
                        div()
                            .min_w(px(22.0))
                            .mt(px(1.0))
                            .flex_shrink_0()
                            .text_size(gpui::rems(0.92))
                            .text_color(palette.text_muted)
                            .child(format!("{}.", start + idx as u64))
                            .into_any_element()
                    } else {
                        let bullet = match depth % 3 {
                            0 => "•",
                            1 => "◦",
                            _ => "▪",
                        };
                        div()
                            .w(px(16.0))
                            .mt(px(1.0))
                            .flex_shrink_0()
                            .text_size(gpui::rems(1.02))
                            .text_color(palette.text_muted)
                            .child(bullet)
                            .into_any_element()
                    };

                    let mut body = div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .gap(px(6.0));
                    for child in &item.blocks {
                        body = body.child(self.render_block(child, depth + 1, next_uid, cx));
                    }

                    list = list.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(8.0))
                            .child(marker)
                            .child(body),
                    );
                }

                list.into_any_element()
            }
            MdBlock::Table(table) => self.render_table(table, next_uid, cx),
            MdBlock::ThematicBreak => div()
                .w_full()
                .my(px(6.0))
                .h(px(1.0))
                .bg(palette.border)
                .into_any_element(),
            MdBlock::Image { src, alt } => self.render_image_block(src, alt, next_uid, cx),
            MdBlock::FootnoteDefinition { label, blocks } => {
                let mut container = div()
                    .w_full()
                    .mt(px(4.0))
                    .pt(px(8.0))
                    .border_t_1()
                    .border_color(palette.border_subtle)
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(8.0))
                    .child(
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(palette.surface_bg)
                            .text_xs()
                            .text_color(palette.text_muted)
                            .child(format!("[^{label}]")),
                    );

                let mut body = div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0));
                for child in blocks {
                    body = body.child(self.render_block(child, depth + 1, next_uid, cx));
                }
                container = container.child(body);
                container.into_any_element()
            }
        }
    }

    fn render_code_block(
        &self,
        block_id: usize,
        lang: Option<&str>,
        is_mermaid: bool,
        code: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let is_copied = self
            .copied_code_block
            .map(|(id, _)| id == block_id)
            .unwrap_or(false);

        let badge_text = if is_mermaid {
            "Mermaid（V1 源码展示）".to_string()
        } else {
            lang.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| "Code".to_string())
        };

        let copy_label = if is_copied {
            "已复制"
        } else if is_mermaid {
            "复制源码"
        } else {
            "复制"
        };

        let code_for_copy = code.to_string();
        let header = div()
            .px(px(12.0))
            .py(px(6.0))
            .bg(palette.surface_bg)
            .border_b_1()
            .border_color(palette.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .px(px(6.0))
                            .py(px(1.5))
                            .rounded(px(4.0))
                            .bg(if is_mermaid {
                                palette.accent_soft_bg
                            } else {
                                palette.sidebar_bg
                            })
                            .text_xs()
                            .text_color(if is_mermaid {
                                palette.accent
                            } else {
                                palette.text_secondary
                            })
                            .child(badge_text),
                    ),
            )
            .child(
                div()
                    .id(("md-copy-code", block_id))
                    .px(px(9.0))
                    .py(px(2.5))
                    .rounded(px(4.0))
                    .bg(if is_copied {
                        palette.accent_soft_bg
                    } else {
                        palette.sidebar_bg
                    })
                    .hover(move |s| s.bg(palette.surface_hover_bg))
                    .border_1()
                    .border_color(if is_copied {
                        palette.status_connected
                    } else {
                        palette.border
                    })
                    .cursor(CursorStyle::PointingHand)
                    .text_xs()
                    .text_color(if is_copied {
                        palette.status_connected
                    } else {
                        palette.text_secondary
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.copy_code_block(block_id, code_for_copy.clone(), cx);
                        }),
                    )
                    .child(copy_label),
            );

        let code_line_h = ((self.font_size - 0.5).max(10.0) * self.line_height_multiplier)
            .ceil()
            .max(16.0);
        let mut code_body = div()
            .id(("md-code-scroll", block_id))
            .w_full()
            .overflow_x_scroll()
            .px(px(14.0))
            .py(px(12.0))
            .bg(palette.sidebar_secondary_bg)
            .font_family(self.mono_font_family.clone())
            .text_size(px((self.font_size - 0.5).max(10.0)))
            .line_height(px(code_line_h))
            .flex()
            .flex_col()
            .gap(px(1.0));

        if let Some(highlighted_lines) = self.code_highlights.get(&block_id) {
            if highlighted_lines.is_empty() {
                code_body = code_body.child(div().whitespace_nowrap().child(" "));
            } else {
                for line in highlighted_lines {
                    let display = if line.text.is_empty() {
                        " ".to_string()
                    } else {
                        line.text.clone()
                    };
                    let highlights = if line.text.is_empty() {
                        Vec::new()
                    } else {
                        build_line_highlights(&line.text, &line.spans, &[], &palette)
                    };
                    let styled = if highlights.is_empty() {
                        StyledText::new(display)
                    } else {
                        StyledText::new(display).with_highlights(highlights)
                    };
                    code_body = code_body.child(
                        div()
                            .whitespace_nowrap()
                            .text_color(palette.text_primary)
                            .child(styled),
                    );
                }
            }
        } else {
            for line in split_lines_lossless(code) {
                let display = if line.is_empty() {
                    " ".to_string()
                } else {
                    line
                };
                code_body = code_body.child(
                    div()
                        .whitespace_nowrap()
                        .text_color(palette.text_primary)
                        .child(display),
                );
            }
        }

        div()
            .w_full()
            .rounded(px(8.0))
            .border_1()
            .border_color(palette.border)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(header)
            .child(code_body)
            .into_any_element()
    }

    fn render_table(
        &self,
        table: &MdTable,
        next_uid: &mut usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let col_count = table
            .headers
            .len()
            .max(table.rows.iter().map(Vec::len).max().unwrap_or(0))
            .max(1);

        let table_id = *next_uid;
        *next_uid += 1;

        let mut grid = div()
            .min_w_full()
            .flex()
            .flex_col()
            .border_1()
            .border_color(palette.border)
            .rounded(px(6.0))
            .overflow_hidden();

        if !table.headers.is_empty() {
            let mut header_row = div()
                .w_full()
                .flex()
                .flex_row()
                .bg(palette.surface_bg)
                .border_b_1()
                .border_color(palette.border);

            for col_idx in 0..col_count {
                let align = table
                    .alignments
                    .get(col_idx)
                    .copied()
                    .unwrap_or(MdAlignment::None);
                let cell_inlines = table
                    .headers
                    .get(col_idx)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);

                let mut cell = div()
                    .flex_1()
                    .min_w(px(110.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .flex()
                    .items_center()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(gpui::rems(0.92))
                    .text_color(palette.text_primary)
                    .child(self.render_inlines_with_images(cell_inlines, next_uid, cx));

                cell = apply_cell_alignment(cell, align);
                if col_idx + 1 < col_count {
                    cell = cell.border_r_1().border_color(palette.border_subtle);
                }
                header_row = header_row.child(cell);
            }
            grid = grid.child(header_row);
        }

        for (row_idx, row) in table.rows.iter().enumerate() {
            let row_bg = if row_idx % 2 == 1 {
                palette.sidebar_secondary_bg
            } else {
                palette.window_bg
            };
            let mut row_el = div().w_full().flex().flex_row().bg(row_bg);
            if row_idx + 1 < table.rows.len() {
                row_el = row_el.border_b_1().border_color(palette.border_subtle);
            }

            for col_idx in 0..col_count {
                let align = table
                    .alignments
                    .get(col_idx)
                    .copied()
                    .unwrap_or(MdAlignment::None);
                let cell_inlines = row.get(col_idx).map(Vec::as_slice).unwrap_or(&[]);
                let mut cell = div()
                    .flex_1()
                    .min_w(px(110.0))
                    .px(px(12.0))
                    .py(px(7.0))
                    .flex()
                    .items_center()
                    .text_size(gpui::rems(0.92))
                    .text_color(palette.text_primary)
                    .child(self.render_inlines_with_images(cell_inlines, next_uid, cx));

                cell = apply_cell_alignment(cell, align);
                if col_idx + 1 < col_count {
                    cell = cell.border_r_1().border_color(palette.border_subtle);
                }
                row_el = row_el.child(cell);
            }
            grid = grid.child(row_el);
        }

        div()
            .id(("md-table-scroll", table_id))
            .w_full()
            .overflow_x_scroll()
            .child(grid)
            .into_any_element()
    }

    fn render_image_block(
        &self,
        src: &str,
        alt: &str,
        next_uid: &mut usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let uid = *next_uid;
        *next_uid += 1;

        let state = self.image_cache.get(src);
        let alt_caption = alt.trim();

        match state {
            Some(MdImageState::Loaded {
                image,
                width,
                height,
            }) => {
                let display_w = (*width as f32).clamp(24.0, 780.0);
                let aspect = (*height as f32).max(1.0) / (*width as f32).max(1.0);
                let display_h = (display_w * aspect).clamp(24.0, 560.0);

                let mut figure = div()
                    .w_full()
                    .my(px(4.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .max_w_full()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(palette.border_subtle)
                            .overflow_hidden()
                            .bg(palette.sidebar_secondary_bg)
                            .child(
                                img(image.clone())
                                    .max_w_full()
                                    .w(px(display_w))
                                    .h(px(display_h))
                                    .object_fit(ObjectFit::Contain),
                            ),
                    );
                if !alt_caption.is_empty() {
                    figure = figure.child(
                        div()
                            .text_xs()
                            .text_color(palette.text_muted)
                            .child(alt_caption.to_string()),
                    );
                }
                figure.into_any_element()
            }
            Some(MdImageState::SvgFallback {
                width,
                height,
                byte_len,
            }) => {
                let dim = match (width, height) {
                    (Some(w), Some(h)) => format!("{w} × {h}"),
                    _ => "SVG 矢量图".to_string(),
                };
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(6.0))
                    .bg(palette.surface_bg)
                    .border_1()
                    .border_color(palette.border)
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.text_primary)
                            .child(format!(
                                "SVG 图片: {} ({dim} · {})",
                                if alt_caption.is_empty() {
                                    src
                                } else {
                                    alt_caption
                                },
                                format_byte_size(*byte_len as u64)
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.text_muted)
                            .child(src.to_string()),
                    )
                    .into_any_element()
            }
            Some(MdImageState::RemoteUrl(url)) => {
                let url_for_click = url.clone();
                let on_open_url = self.on_open_url.clone();
                div()
                    .id(("md-remote-img-card", uid))
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(6.0))
                    .bg(palette.surface_bg)
                    .hover(move |s| s.bg(palette.surface_hover_bg))
                    .border_1()
                    .border_color(palette.border)
                    .cursor(CursorStyle::PointingHand)
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        if let Some(cb) = &on_open_url {
                            cb(url_for_click.clone(), window, cx);
                        }
                    })
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.accent)
                            .child(format!(
                                "外部网络图片（点击在浏览器打开）: {}",
                                if alt_caption.is_empty() {
                                    url.as_str()
                                } else {
                                    alt_caption
                                }
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.text_muted)
                            .child(url.clone()),
                    )
                    .into_any_element()
            }
            Some(MdImageState::Failed(err)) => div()
                .px(px(12.0))
                .py(px(10.0))
                .rounded(px(6.0))
                .bg(palette.surface_bg)
                .border_1()
                .border_color(palette.border)
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .text_xs()
                        .text_color(palette.danger_fg)
                        .child(format!(
                            "图片加载失败: {}",
                            if alt_caption.is_empty() {
                                src
                            } else {
                                alt_caption
                            }
                        )),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(palette.text_muted)
                        .child(format!("{src} ({err})")),
                )
                .into_any_element(),
            Some(MdImageState::Loading) | None => {
                let _ = cx;
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(6.0))
                    .bg(palette.surface_bg)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .text_xs()
                    .text_color(palette.text_muted)
                    .child(format!("正在加载图片: {src} ..."))
                    .into_any_element()
            }
        }
    }

    fn render_inlines_with_images(
        &self,
        inlines: &[MdInline],
        next_uid: &mut usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let flattened = flatten_inlines(inlines, &palette);

        let text_el: Option<AnyElement> = if !flattened.text.is_empty() {
            let styled = if flattened.highlights.is_empty() {
                StyledText::new(flattened.text.clone())
            } else {
                StyledText::new(flattened.text.clone()).with_highlights(flattened.highlights)
            };

            if flattened.links.is_empty() {
                Some(styled.into_any_element())
            } else {
                let uid = *next_uid;
                *next_uid += 1;
                let ranges: Vec<Range<usize>> =
                    flattened.links.iter().map(|(r, _)| r.clone()).collect();
                let dests: Vec<String> = flattened.links.iter().map(|(_, d)| d.clone()).collect();
                let entity = cx.entity().clone();

                let interactive = InteractiveText::new(("md-rich-text", uid), styled).on_click(
                    ranges,
                    move |range_idx, window, cx| {
                        if let Some(dest) = dests.get(range_idx) {
                            let (md_path, home_dir, on_open_file, on_open_url) = {
                                let view = entity.read(cx);
                                (
                                    view.path.clone(),
                                    view.home_dir.clone(),
                                    view.on_open_file.clone(),
                                    view.on_open_url.clone(),
                                )
                            };
                            dispatch_markdown_link(
                                dest,
                                &md_path,
                                home_dir.as_deref(),
                                on_open_file.as_ref(),
                                on_open_url.as_ref(),
                                window,
                                cx,
                            );
                        }
                    },
                );
                Some(interactive.into_any_element())
            }
        } else {
            None
        };

        if flattened.inline_images.is_empty() {
            return text_el.unwrap_or_else(|| div().into_any_element());
        }

        let mut col = div().w_full().flex().flex_col().gap(px(8.0));
        if let Some(el) = text_el {
            col = col.child(el);
        }
        for (src, alt) in flattened.inline_images {
            col = col.child(self.render_image_block(&src, &alt, next_uid, cx));
        }
        col.into_any_element()
    }
}

impl Focusable for MarkdownViewerView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MarkdownViewerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_editor_synced(window, cx);

        if self.pending_focus_search {
            self.pending_focus_search = false;
            window.focus(&self.search_focus_handle);
        }

        let mut root = div()
            .id("markdown-viewer-root")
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

        if self.truncated && matches!(self.load_state, MdLoadState::Ready) {
            root = root.child(self.render_truncation_banner());
        }

        if self.search_open && matches!(self.load_state, MdLoadState::Ready) {
            root = root.child(self.render_search_bar(window, cx));
        }

        match &self.load_state {
            MdLoadState::Loading => {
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
                                .child("正在加载 Markdown 文件..."),
                        ),
                );
            }
            MdLoadState::Error(err) => {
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
                                        .child("无法读取 Markdown 文件"),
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
            MdLoadState::Ready => match self.mode {
                MarkdownViewMode::Source => {
                    root = root.child(self.render_source_pane(cx));
                }
                MarkdownViewMode::Preview => {
                    root = root.child(
                        div()
                            .flex_1()
                            .size_full()
                            .min_h(px(0.0))
                            .flex()
                            .flex_row()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .h_full()
                                    .flex()
                                    .flex_col()
                                    .overflow_hidden()
                                    .child(self.render_source_pane(cx)),
                            )
                            .child(
                                div()
                                    .w(px(1.0))
                                    .h_full()
                                    .flex_shrink_0()
                                    .bg(self.palette.border),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .h_full()
                                    .flex()
                                    .flex_col()
                                    .overflow_hidden()
                                    .child(self.render_preview_pane(cx)),
                            ),
                    );
                }
            },
        }

        root
    }
}

fn apply_cell_alignment(el: gpui::Div, align: MdAlignment) -> gpui::Div {
    match align {
        MdAlignment::Center => el.justify_center(),
        MdAlignment::Right => el.justify_end(),
        MdAlignment::Left | MdAlignment::None => el.justify_start(),
    }
}

/// Returns true if `path` has an `.html` or `.htm` file extension (case-insensitive).
pub fn is_html_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "html" | "htm"))
}

fn parse_and_highlight_document(source: &str, is_html: bool, is_dark: bool) -> ParsedMarkdownData {
    let blocks = if is_html {
        parse_html_blocks(source)
    } else {
        parse_markdown_blocks(source)
    };
    let mut code_highlights = HashMap::new();
    highlight_code_blocks_recursive(&blocks, is_dark, &mut code_highlights);
    ParsedMarkdownData {
        blocks,
        code_highlights,
    }
}

#[derive(Debug, Clone)]
enum HtmlToken {
    StartTag {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    },
    EndTag(String),
    Text(String),
}

fn is_void_html_tag(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_raw_skip_html_tag(name: &str) -> bool {
    matches!(name, "script" | "style" | "noscript" | "template")
}

fn tokenize_html(input: &str) -> Vec<HtmlToken> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        if bytes[i] == b'<' {
            // HTML comment: <!-- ... -->
            if input[i..].starts_with("<!--") {
                if let Some(end_rel) = input[i + 4..].find("-->") {
                    i = i + 4 + end_rel + 3;
                } else {
                    break;
                }
                continue;
            }
            // DOCTYPE / processing instruction: <! ... > or <? ... >
            if input[i..].starts_with("<!") || input[i..].starts_with("<?") {
                if let Some(end_rel) = input[i + 2..].find('>') {
                    i = i + 2 + end_rel + 1;
                } else {
                    break;
                }
                continue;
            }
            // Find matching '>' respecting quoted attribute values
            let mut j = i + 1;
            let mut quote: Option<u8> = None;
            while j < len {
                let b = bytes[j];
                if let Some(q) = quote {
                    if b == q {
                        quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    break;
                }
                j += 1;
            }
            if j >= len {
                tokens.push(HtmlToken::Text(input[i..].to_string()));
                break;
            }

            let raw_tag = input[i + 1..j].trim();
            i = j + 1;

            if raw_tag.is_empty() {
                continue;
            }
            if let Some(rest) = raw_tag.strip_prefix('/') {
                let name = rest
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !name.is_empty() {
                    tokens.push(HtmlToken::EndTag(name));
                }
                continue;
            }

            let (tag_body, explicit_self_closing) = if let Some(stripped) = raw_tag.strip_suffix('/')
            {
                (stripped.trim_end(), true)
            } else {
                (raw_tag, false)
            };

            let name_end = tag_body
                .find(|c: char| c.is_whitespace())
                .unwrap_or(tag_body.len());
            let name = tag_body[..name_end].to_ascii_lowercase();
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b':') {
                tokens.push(HtmlToken::Text(format!("<{raw_tag}>")));
                continue;
            }

            let attrs_str = tag_body[name_end..].trim();
            let attrs = parse_html_attrs(attrs_str);
            let self_closing = explicit_self_closing || is_void_html_tag(&name);

            if is_raw_skip_html_tag(&name) && !self_closing {
                let close_needle = format!("</{name}");
                let rest_lower = input[i..].to_ascii_lowercase();
                if let Some(close_rel) = rest_lower.find(&close_needle) {
                    let after_open = i + close_rel + close_needle.len();
                    if let Some(gt_rel) = input[after_open..].find('>') {
                        i = after_open + gt_rel + 1;
                    } else {
                        i = len;
                    }
                } else {
                    i = len;
                }
                continue;
            }

            tokens.push(HtmlToken::StartTag {
                name,
                attrs,
                self_closing,
            });
        } else {
            let next_lt = input[i..].find('<').map(|rel| i + rel).unwrap_or(len);
            tokens.push(HtmlToken::Text(input[i..next_lt].to_string()));
            i = next_lt;
        }
    }

    tokens
}

fn parse_html_attrs(input: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = input[name_start..i].to_ascii_lowercase();
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let raw = &input[val_start..i];
                if i < len {
                    i += 1;
                }
                decode_html_entities(raw)
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                decode_html_entities(&input[val_start..i])
            }
        } else {
            String::new()
        };
        if !name.is_empty() {
            attrs.push((name, value));
        }
    }
    attrs
}

fn html_attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = input[i + 1..].find(';') {
                if semi_rel <= 12 {
                    let entity = &input[i + 1..i + 1 + semi_rel];
                    if let Some(decoded) = decode_single_entity(entity) {
                        out.push_str(&decoded);
                        i = i + 1 + semi_rel + 1;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
        let code = u32::from_str_radix(hex, 16).ok()?;
        return char::from_u32(code).map(|c| c.to_string());
    }
    if let Some(dec) = entity.strip_prefix('#') {
        let code = dec.parse::<u32>().ok()?;
        return char::from_u32(code).map(|c| c.to_string());
    }
    let s = match entity {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "…",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "laquo" => "«",
        "raquo" => "»",
        "bull" => "•",
        _ => return None,
    };
    Some(s.to_string())
}

fn collapse_html_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_ws = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

fn trim_inlines(inlines: &mut Vec<MdInline>) {
    while let Some(first) = inlines.first_mut() {
        match first {
            MdInline::Text(s) => {
                let trimmed = s.trim_start().to_string();
                if trimmed.is_empty() {
                    inlines.remove(0);
                } else {
                    *s = trimmed;
                    break;
                }
            }
            MdInline::SoftBreak => {
                inlines.remove(0);
            }
            _ => break,
        }
    }
    while let Some(last) = inlines.last_mut() {
        match last {
            MdInline::Text(s) => {
                let trimmed = s.trim_end().to_string();
                if trimmed.is_empty() {
                    inlines.pop();
                } else {
                    *s = trimmed;
                    break;
                }
            }
            MdInline::SoftBreak => {
                inlines.pop();
            }
            _ => break,
        }
    }
}

fn find_matching_end_tag(tokens: &[HtmlToken], start_idx: usize, tag_name: &str) -> usize {
    let mut depth = 1usize;
    let mut i = start_idx;
    while i < tokens.len() {
        match &tokens[i] {
            HtmlToken::StartTag {
                name, self_closing, ..
            } if !self_closing && name == tag_name => {
                depth += 1;
            }
            HtmlToken::EndTag(name) if name == tag_name => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    tokens.len()
}

pub(crate) fn parse_html_blocks(source: &str) -> Vec<MdBlock> {
    let tokens = tokenize_html(source);
    let body_slice = extract_html_body_slice(&tokens);
    let mut next_code_id = 0usize;
    parse_html_block_slice(body_slice, &mut next_code_id)
}

fn extract_html_body_slice(tokens: &[HtmlToken]) -> &[HtmlToken] {
    for (idx, tok) in tokens.iter().enumerate() {
        if let HtmlToken::StartTag {
            name, self_closing, ..
        } = tok
        {
            if name == "body" && !self_closing {
                let end = find_matching_end_tag(tokens, idx + 1, "body");
                return &tokens[idx + 1..end];
            }
        }
    }
    tokens
}

fn is_block_html_tag(name: &str) -> bool {
    matches!(
        name,
        "h1" | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "p"
            | "hr"
            | "pre"
            | "blockquote"
            | "ul"
            | "ol"
            | "table"
            | "div"
            | "section"
            | "article"
            | "main"
            | "header"
            | "footer"
            | "nav"
            | "aside"
            | "figure"
            | "figcaption"
            | "head"
            | "title"
    )
}

fn parse_html_block_slice(tokens: &[HtmlToken], next_code_id: &mut usize) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let mut pending_inlines: Vec<MdInline> = Vec::new();
    let mut i = 0usize;

    let flush_pending = |pending: &mut Vec<MdInline>, out: &mut Vec<MdBlock>| {
        trim_inlines(pending);
        if !pending.is_empty() {
            out.push(MdBlock::Paragraph(std::mem::take(pending)));
        }
    };

    while i < tokens.len() {
        match &tokens[i] {
            HtmlToken::StartTag {
                name,
                attrs,
                self_closing,
            } if is_block_html_tag(name) => {
                flush_pending(&mut pending_inlines, &mut blocks);
                let tag = name.as_str();
                if tag == "hr" {
                    blocks.push(MdBlock::ThematicBreak);
                    i += 1;
                    continue;
                }
                if *self_closing {
                    i += 1;
                    continue;
                }
                let end = find_matching_end_tag(tokens, i + 1, tag);
                let inner = &tokens[i + 1..end];

                match tag {
                    "head" => {
                        // Skip metadata head block when no explicit <body> wrapper was found.
                    }
                    "title" => {
                        let inlines = parse_html_inline_slice(inner);
                        if !inlines.is_empty() {
                            blocks.push(MdBlock::Heading { level: 1, inlines });
                        }
                    }
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        let level = tag[1..].parse::<u8>().unwrap_or(1);
                        let inlines = parse_html_inline_slice(inner);
                        if !inlines.is_empty() {
                            blocks.push(MdBlock::Heading { level, inlines });
                        }
                    }
                    "p" => {
                        let inlines = parse_html_inline_slice(inner);
                        if !inlines.is_empty() {
                            blocks.push(MdBlock::Paragraph(inlines));
                        }
                    }
                    "pre" => {
                        let (lang, code) = extract_pre_code(inner, attrs);
                        let is_mermaid = lang
                            .as_deref()
                            .is_some_and(|l| l.eq_ignore_ascii_case("mermaid"));
                        let block_id = *next_code_id;
                        *next_code_id += 1;
                        blocks.push(MdBlock::CodeBlock {
                            block_id,
                            lang,
                            is_mermaid,
                            code,
                        });
                    }
                    "blockquote" => {
                        let inner_blocks = parse_html_block_slice(inner, next_code_id);
                        if !inner_blocks.is_empty() {
                            blocks.push(MdBlock::BlockQuote {
                                alert: None,
                                blocks: inner_blocks,
                            });
                        }
                    }
                    "ul" | "ol" => {
                        let ordered_start = if tag == "ol" {
                            let n = html_attr(attrs, "start")
                                .and_then(|s| s.parse::<u64>().ok())
                                .unwrap_or(1);
                            Some(n)
                        } else {
                            None
                        };
                        let items = parse_html_list_items(inner, next_code_id);
                        if !items.is_empty() {
                            blocks.push(MdBlock::List {
                                ordered_start,
                                items,
                            });
                        }
                    }
                    "table" => {
                        if let Some(table) = parse_html_table(inner) {
                            blocks.push(MdBlock::Table(table));
                        }
                    }
                    _ => {
                        // Container tags (div, section, article, main, etc.)
                        let child_blocks = parse_html_block_slice(inner, next_code_id);
                        blocks.extend(child_blocks);
                    }
                }
                i = (end + 1).min(tokens.len());
            }
            HtmlToken::EndTag(_) => {
                i += 1;
            }
            _ => {
                let next_i = consume_one_inline_token(tokens, i, &mut pending_inlines);
                i = next_i;
            }
        }
    }

    flush_pending(&mut pending_inlines, &mut blocks);
    blocks
}

fn extract_pre_code(
    inner: &[HtmlToken],
    pre_attrs: &[(String, String)],
) -> (Option<String>, String) {
    let mut lang = extract_lang_from_class(html_attr(pre_attrs, "class"));
    let mut code = String::new();
    for tok in inner {
        match tok {
            HtmlToken::StartTag { name, attrs, .. } if name == "code" => {
                if lang.is_none() {
                    lang = extract_lang_from_class(html_attr(attrs, "class"));
                }
            }
            HtmlToken::StartTag { name, .. } if name == "br" => {
                code.push('\n');
            }
            HtmlToken::Text(t) => {
                code.push_str(&decode_html_entities(t));
            }
            _ => {}
        }
    }
    let trimmed = code.trim_matches('\n').to_string();
    (lang, trimmed)
}

fn extract_lang_from_class(class_attr: Option<&str>) -> Option<String> {
    let cls = class_attr?;
    for token in cls.split_whitespace() {
        if let Some(lang) = token
            .strip_prefix("language-")
            .or_else(|| token.strip_prefix("lang-"))
        {
            if !lang.is_empty() {
                return Some(lang.to_string());
            }
        }
    }
    None
}

fn parse_html_list_items(tokens: &[HtmlToken], next_code_id: &mut usize) -> Vec<MdListItem> {
    let mut items = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        if let HtmlToken::StartTag {
            name, self_closing, ..
        } = &tokens[i]
        {
            if name == "li" && !self_closing {
                let end = find_matching_end_tag(tokens, i + 1, "li");
                let inner = &tokens[i + 1..end];
                let item_blocks = parse_html_block_slice(inner, next_code_id);
                if !item_blocks.is_empty() {
                    items.push(MdListItem {
                        checked: None,
                        blocks: item_blocks,
                    });
                }
                i = (end + 1).min(tokens.len());
                continue;
            }
        }
        i += 1;
    }
    items
}

fn parse_html_table(tokens: &[HtmlToken]) -> Option<MdTable> {
    let mut headers: Vec<Vec<MdInline>> = Vec::new();
    let mut rows: Vec<Vec<Vec<MdInline>>> = Vec::new();
    let mut i = 0usize;

    while i < tokens.len() {
        if let HtmlToken::StartTag {
            name, self_closing, ..
        } = &tokens[i]
        {
            if name == "tr" && !self_closing {
                let end = find_matching_end_tag(tokens, i + 1, "tr");
                let tr_inner = &tokens[i + 1..end];
                let mut row_cells: Vec<Vec<MdInline>> = Vec::new();
                let mut is_header_row = false;
                let mut j = 0usize;
                while j < tr_inner.len() {
                    if let HtmlToken::StartTag {
                        name: cell_name,
                        self_closing: cell_sc,
                        ..
                    } = &tr_inner[j]
                    {
                        if (cell_name == "th" || cell_name == "td") && !cell_sc {
                            if cell_name == "th" {
                                is_header_row = true;
                            }
                            let cell_end = find_matching_end_tag(tr_inner, j + 1, cell_name);
                            let cell_inlines = parse_html_inline_slice(&tr_inner[j + 1..cell_end]);
                            row_cells.push(cell_inlines);
                            j = (cell_end + 1).min(tr_inner.len());
                            continue;
                        }
                    }
                    j += 1;
                }
                if !row_cells.is_empty() {
                    if is_header_row && headers.is_empty() {
                        headers = row_cells;
                    } else {
                        rows.push(row_cells);
                    }
                }
                i = (end + 1).min(tokens.len());
                continue;
            }
        }
        i += 1;
    }

    if headers.is_empty() && rows.is_empty() {
        return None;
    }
    let col_count = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    Some(MdTable {
        alignments: vec![MdAlignment::Left; col_count],
        headers,
        rows,
    })
}

fn parse_html_inline_slice(tokens: &[HtmlToken]) -> Vec<MdInline> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        i = consume_one_inline_token(tokens, i, &mut out);
    }
    trim_inlines(&mut out);
    out
}

fn consume_one_inline_token(
    tokens: &[HtmlToken],
    idx: usize,
    out: &mut Vec<MdInline>,
) -> usize {
    match &tokens[idx] {
        HtmlToken::Text(raw) => {
            let decoded = decode_html_entities(raw);
            let collapsed = collapse_html_whitespace(&decoded);
            if !collapsed.is_empty() {
                out.push(MdInline::Text(collapsed));
            }
            idx + 1
        }
        HtmlToken::EndTag(_) => idx + 1,
        HtmlToken::StartTag {
            name,
            attrs,
            self_closing,
        } => {
            let tag = name.as_str();
            if tag == "br" {
                out.push(MdInline::HardBreak);
                return idx + 1;
            }
            if tag == "img" {
                let src = html_attr(attrs, "src").unwrap_or("").trim().to_string();
                let alt = html_attr(attrs, "alt").unwrap_or("").trim().to_string();
                if !src.is_empty() {
                    out.push(MdInline::Image { src, alt });
                }
                return idx + 1;
            }
            if *self_closing {
                return idx + 1;
            }
            let end = find_matching_end_tag(tokens, idx + 1, tag);
            let inner = &tokens[idx + 1..end];
            match tag {
                "strong" | "b" => {
                    let children = parse_html_inline_slice(inner);
                    if !children.is_empty() {
                        out.push(MdInline::Strong(children));
                    }
                }
                "em" | "i" => {
                    let children = parse_html_inline_slice(inner);
                    if !children.is_empty() {
                        out.push(MdInline::Emphasis(children));
                    }
                }
                "del" | "s" | "strike" => {
                    let children = parse_html_inline_slice(inner);
                    if !children.is_empty() {
                        out.push(MdInline::Strikethrough(children));
                    }
                }
                "code" | "kbd" | "samp" => {
                    let mut text = String::new();
                    for tok in inner {
                        if let HtmlToken::Text(t) = tok {
                            text.push_str(&decode_html_entities(t));
                        }
                    }
                    if !text.is_empty() {
                        out.push(MdInline::Code(text));
                    }
                }
                "a" => {
                    let dest = html_attr(attrs, "href").unwrap_or("").trim().to_string();
                    let title = html_attr(attrs, "title").unwrap_or("").trim().to_string();
                    let children = parse_html_inline_slice(inner);
                    if !dest.is_empty() && !children.is_empty() {
                        out.push(MdInline::Link {
                            dest,
                            title,
                            children,
                        });
                    } else {
                        out.extend(children);
                    }
                }
                _ => {
                    let children = parse_html_inline_slice(inner);
                    out.extend(children);
                }
            }
            (end + 1).min(tokens.len())
        }
    }
}

fn highlight_code_blocks_recursive(
    blocks: &[MdBlock],
    is_dark: bool,
    out: &mut HashMap<usize, Vec<HighlightedLine>>,
) {
    for block in blocks {
        match block {
            MdBlock::CodeBlock {
                block_id,
                lang,
                is_mermaid,
                code,
            } => {
                let hint = if *is_mermaid {
                    "mermaid"
                } else {
                    lang.as_deref().unwrap_or("txt")
                };
                let doc = highlight_code_lines(code, hint, is_dark);
                out.insert(*block_id, doc.lines);
            }
            MdBlock::BlockQuote { blocks, .. } | MdBlock::FootnoteDefinition { blocks, .. } => {
                highlight_code_blocks_recursive(blocks, is_dark, out);
            }
            MdBlock::List { items, .. } => {
                for item in items {
                    highlight_code_blocks_recursive(&item.blocks, is_dark, out);
                }
            }
            _ => {}
        }
    }
}

/// Parses CommonMark + GFM (tables, task lists, strikethrough, footnotes, GitHub Alerts, Mermaid)
/// into a strongly typed block AST.
pub(crate) fn parse_markdown_blocks(source: &str) -> Vec<MdBlock> {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;

    enum BlockFrame {
        Document(Vec<MdBlock>),
        Heading {
            level: u8,
            inlines: Vec<MdInline>,
        },
        Paragraph(Vec<MdInline>),
        BlockQuote {
            alert: Option<MdAlertKind>,
            blocks: Vec<MdBlock>,
        },
        CodeBlock {
            block_id: usize,
            lang: Option<String>,
            is_mermaid: bool,
            code: String,
        },
        List {
            ordered_start: Option<u64>,
            items: Vec<MdListItem>,
        },
        ListItem {
            checked: Option<bool>,
            blocks: Vec<MdBlock>,
            loose_inlines: Vec<MdInline>,
        },
        Table {
            alignments: Vec<MdAlignment>,
            headers: Vec<Vec<MdInline>>,
            rows: Vec<Vec<Vec<MdInline>>>,
            in_head: bool,
            current_row: Vec<Vec<MdInline>>,
        },
        TableCell(Vec<MdInline>),
        FootnoteDefinition {
            label: String,
            blocks: Vec<MdBlock>,
        },
    }

    enum InlineFrame {
        Strong(Vec<MdInline>),
        Emphasis(Vec<MdInline>),
        Strikethrough(Vec<MdInline>),
        Link {
            dest: String,
            title: String,
            children: Vec<MdInline>,
        },
        Image {
            src: String,
            alt: String,
        },
    }

    fn flush_item_inlines(frame: &mut BlockFrame) {
        if let BlockFrame::ListItem {
            blocks,
            loose_inlines,
            ..
        } = frame
        {
            if !loose_inlines.is_empty() {
                let taken = std::mem::take(loose_inlines);
                blocks.push(paragraph_or_image_block(taken));
            }
        }
    }

    fn push_inline(
        block_stack: &mut [BlockFrame],
        inline_stack: &mut [InlineFrame],
        inline: MdInline,
    ) {
        if let Some(top_inline) = inline_stack.last_mut() {
            match top_inline {
                InlineFrame::Strong(v)
                | InlineFrame::Emphasis(v)
                | InlineFrame::Strikethrough(v)
                | InlineFrame::Link { children: v, .. } => {
                    v.push(inline);
                }
                InlineFrame::Image { alt, .. } => {
                    extract_plain_text_into(&inline, alt);
                }
            }
            return;
        }

        if let Some(top_block) = block_stack.last_mut() {
            match top_block {
                BlockFrame::Heading { inlines, .. }
                | BlockFrame::Paragraph(inlines)
                | BlockFrame::TableCell(inlines)
                | BlockFrame::ListItem {
                    loose_inlines: inlines,
                    ..
                } => inlines.push(inline),
                BlockFrame::CodeBlock { code, .. } => {
                    extract_plain_text_into(&inline, code);
                }
                _ => {}
            }
        }
    }

    fn push_block(block_stack: &mut [BlockFrame], block: MdBlock) {
        if let Some(parent) = block_stack.last_mut() {
            match parent {
                BlockFrame::Document(v)
                | BlockFrame::BlockQuote { blocks: v, .. }
                | BlockFrame::FootnoteDefinition { blocks: v, .. } => v.push(block),
                BlockFrame::ListItem {
                    blocks,
                    loose_inlines,
                    ..
                } => {
                    if !loose_inlines.is_empty() {
                        let taken = std::mem::take(loose_inlines);
                        blocks.push(paragraph_or_image_block(taken));
                    }
                    blocks.push(block);
                }
                _ => {}
            }
        }
    }

    let mut block_stack = vec![BlockFrame::Document(Vec::new())];
    let mut inline_stack: Vec<InlineFrame> = Vec::new();
    let mut next_code_block_id = 0usize;

    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    if let Some(top) = block_stack.last_mut() {
                        flush_item_inlines(top);
                    }
                    block_stack.push(BlockFrame::Paragraph(Vec::new()));
                }
                Tag::Heading { level, .. } => {
                    let lvl = match level {
                        HeadingLevel::H1 => 1,
                        HeadingLevel::H2 => 2,
                        HeadingLevel::H3 => 3,
                        HeadingLevel::H4 => 4,
                        HeadingLevel::H5 => 5,
                        HeadingLevel::H6 => 6,
                    };
                    block_stack.push(BlockFrame::Heading {
                        level: lvl,
                        inlines: Vec::new(),
                    });
                }
                Tag::BlockQuote(kind) => {
                    if let Some(top) = block_stack.last_mut() {
                        flush_item_inlines(top);
                    }
                    block_stack.push(BlockFrame::BlockQuote {
                        alert: kind.map(MdAlertKind::from_cmark),
                        blocks: Vec::new(),
                    });
                }
                Tag::CodeBlock(kind) => {
                    if let Some(top) = block_stack.last_mut() {
                        flush_item_inlines(top);
                    }
                    let lang_raw = match kind {
                        CodeBlockKind::Indented => None,
                        CodeBlockKind::Fenced(info) => info
                            .split_whitespace()
                            .next()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                    };
                    let is_mermaid = lang_raw
                        .as_deref()
                        .map(|l| l.eq_ignore_ascii_case("mermaid"))
                        .unwrap_or(false);
                    let id = next_code_block_id;
                    next_code_block_id += 1;
                    block_stack.push(BlockFrame::CodeBlock {
                        block_id: id,
                        lang: lang_raw,
                        is_mermaid,
                        code: String::new(),
                    });
                }
                Tag::List(start) => {
                    if let Some(top) = block_stack.last_mut() {
                        flush_item_inlines(top);
                    }
                    block_stack.push(BlockFrame::List {
                        ordered_start: start,
                        items: Vec::new(),
                    });
                }
                Tag::Item => {
                    block_stack.push(BlockFrame::ListItem {
                        checked: None,
                        blocks: Vec::new(),
                        loose_inlines: Vec::new(),
                    });
                }
                Tag::Table(alignments) => {
                    if let Some(top) = block_stack.last_mut() {
                        flush_item_inlines(top);
                    }
                    block_stack.push(BlockFrame::Table {
                        alignments: alignments.into_iter().map(MdAlignment::from).collect(),
                        headers: Vec::new(),
                        rows: Vec::new(),
                        in_head: false,
                        current_row: Vec::new(),
                    });
                }
                Tag::TableHead => {
                    if let Some(BlockFrame::Table {
                        in_head,
                        current_row,
                        ..
                    }) = block_stack.last_mut()
                    {
                        *in_head = true;
                        current_row.clear();
                    }
                }
                Tag::TableRow => {
                    if let Some(BlockFrame::Table { current_row, .. }) = block_stack.last_mut() {
                        current_row.clear();
                    }
                }
                Tag::TableCell => {
                    block_stack.push(BlockFrame::TableCell(Vec::new()));
                }
                Tag::FootnoteDefinition(label) => {
                    block_stack.push(BlockFrame::FootnoteDefinition {
                        label: label.into_string(),
                        blocks: Vec::new(),
                    });
                }
                Tag::Strong => inline_stack.push(InlineFrame::Strong(Vec::new())),
                Tag::Emphasis => inline_stack.push(InlineFrame::Emphasis(Vec::new())),
                Tag::Strikethrough => inline_stack.push(InlineFrame::Strikethrough(Vec::new())),
                Tag::Link {
                    dest_url, title, ..
                } => inline_stack.push(InlineFrame::Link {
                    dest: dest_url.into_string(),
                    title: title.into_string(),
                    children: Vec::new(),
                }),
                Tag::Image { dest_url, .. } => inline_stack.push(InlineFrame::Image {
                    src: dest_url.into_string(),
                    alt: String::new(),
                }),
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Paragraph => {
                    if let Some(BlockFrame::Paragraph(inlines)) = block_stack.pop() {
                        push_block(&mut block_stack, paragraph_or_image_block(inlines));
                    }
                }
                TagEnd::Heading(_) => {
                    if let Some(BlockFrame::Heading { level, inlines }) = block_stack.pop() {
                        push_block(&mut block_stack, MdBlock::Heading { level, inlines });
                    }
                }
                TagEnd::BlockQuote(_) => {
                    if let Some(BlockFrame::BlockQuote {
                        mut alert,
                        mut blocks,
                    }) = block_stack.pop()
                    {
                        if alert.is_none() {
                            alert = extract_fallback_github_alert(&mut blocks);
                        }
                        push_block(&mut block_stack, MdBlock::BlockQuote { alert, blocks });
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(BlockFrame::CodeBlock {
                        block_id,
                        lang,
                        is_mermaid,
                        code,
                    }) = block_stack.pop()
                    {
                        push_block(
                            &mut block_stack,
                            MdBlock::CodeBlock {
                                block_id,
                                lang,
                                is_mermaid,
                                code,
                            },
                        );
                    }
                }
                TagEnd::Item => {
                    if let Some(mut item_frame) = block_stack.pop() {
                        flush_item_inlines(&mut item_frame);
                        if let BlockFrame::ListItem {
                            checked, blocks, ..
                        } = item_frame
                        {
                            if let Some(BlockFrame::List { items, .. }) = block_stack.last_mut() {
                                items.push(MdListItem { checked, blocks });
                            }
                        }
                    }
                }
                TagEnd::List(_) => {
                    if let Some(BlockFrame::List {
                        ordered_start,
                        items,
                    }) = block_stack.pop()
                    {
                        push_block(
                            &mut block_stack,
                            MdBlock::List {
                                ordered_start,
                                items,
                            },
                        );
                    }
                }
                TagEnd::TableCell => {
                    if let Some(BlockFrame::TableCell(inlines)) = block_stack.pop() {
                        if let Some(BlockFrame::Table { current_row, .. }) = block_stack.last_mut()
                        {
                            current_row.push(inlines);
                        }
                    }
                }
                TagEnd::TableHead => {
                    if let Some(BlockFrame::Table {
                        headers,
                        in_head,
                        current_row,
                        ..
                    }) = block_stack.last_mut()
                    {
                        *headers = std::mem::take(current_row);
                        *in_head = false;
                    }
                }
                TagEnd::TableRow => {
                    if let Some(BlockFrame::Table {
                        rows,
                        in_head,
                        current_row,
                        headers,
                        ..
                    }) = block_stack.last_mut()
                    {
                        let row = std::mem::take(current_row);
                        if *in_head {
                            *headers = row;
                        } else {
                            rows.push(row);
                        }
                    }
                }
                TagEnd::Table => {
                    if let Some(BlockFrame::Table {
                        alignments,
                        headers,
                        rows,
                        ..
                    }) = block_stack.pop()
                    {
                        push_block(
                            &mut block_stack,
                            MdBlock::Table(MdTable {
                                alignments,
                                headers,
                                rows,
                            }),
                        );
                    }
                }
                TagEnd::FootnoteDefinition => {
                    if let Some(BlockFrame::FootnoteDefinition { label, blocks }) =
                        block_stack.pop()
                    {
                        push_block(
                            &mut block_stack,
                            MdBlock::FootnoteDefinition { label, blocks },
                        );
                    }
                }
                TagEnd::Strong => {
                    if let Some(InlineFrame::Strong(children)) = inline_stack.pop() {
                        push_inline(
                            &mut block_stack,
                            &mut inline_stack,
                            MdInline::Strong(children),
                        );
                    }
                }
                TagEnd::Emphasis => {
                    if let Some(InlineFrame::Emphasis(children)) = inline_stack.pop() {
                        push_inline(
                            &mut block_stack,
                            &mut inline_stack,
                            MdInline::Emphasis(children),
                        );
                    }
                }
                TagEnd::Strikethrough => {
                    if let Some(InlineFrame::Strikethrough(children)) = inline_stack.pop() {
                        push_inline(
                            &mut block_stack,
                            &mut inline_stack,
                            MdInline::Strikethrough(children),
                        );
                    }
                }
                TagEnd::Link => {
                    if let Some(InlineFrame::Link {
                        dest,
                        title,
                        children,
                    }) = inline_stack.pop()
                    {
                        push_inline(
                            &mut block_stack,
                            &mut inline_stack,
                            MdInline::Link {
                                dest,
                                title,
                                children,
                            },
                        );
                    }
                }
                TagEnd::Image => {
                    if let Some(InlineFrame::Image { src, alt }) = inline_stack.pop() {
                        push_inline(
                            &mut block_stack,
                            &mut inline_stack,
                            MdInline::Image { src, alt },
                        );
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some(BlockFrame::CodeBlock { code, .. }) = block_stack.last_mut() {
                    if inline_stack.is_empty() {
                        code.push_str(&text);
                        continue;
                    }
                }
                push_inline(
                    &mut block_stack,
                    &mut inline_stack,
                    MdInline::Text(text.into_string()),
                );
            }
            Event::Code(code) => {
                push_inline(
                    &mut block_stack,
                    &mut inline_stack,
                    MdInline::Code(code.into_string()),
                );
            }
            Event::SoftBreak => {
                push_inline(&mut block_stack, &mut inline_stack, MdInline::SoftBreak);
            }
            Event::HardBreak => {
                push_inline(&mut block_stack, &mut inline_stack, MdInline::HardBreak);
            }
            Event::Rule => {
                push_block(&mut block_stack, MdBlock::ThematicBreak);
            }
            Event::TaskListMarker(checked) => {
                for frame in block_stack.iter_mut().rev() {
                    if let BlockFrame::ListItem { checked: slot, .. } = frame {
                        *slot = Some(checked);
                        break;
                    }
                }
            }
            Event::FootnoteReference(label) => {
                push_inline(
                    &mut block_stack,
                    &mut inline_stack,
                    MdInline::FootnoteRef(label.into_string()),
                );
            }
            Event::InlineHtml(html) | Event::Html(html) => {
                let trimmed = html.trim();
                if trimmed.eq_ignore_ascii_case("<br>") || trimmed.eq_ignore_ascii_case("<br/>") || trimmed.eq_ignore_ascii_case("<br />") {
                    push_inline(&mut block_stack, &mut inline_stack, MdInline::HardBreak);
                }
            }
            _ => {}
        }
    }

    match block_stack.into_iter().next() {
        Some(BlockFrame::Document(blocks)) => blocks,
        _ => Vec::new(),
    }
}

fn paragraph_or_image_block(inlines: Vec<MdInline>) -> MdBlock {
    if inlines.len() == 1 {
        if let MdInline::Image { src, alt } = &inlines[0] {
            return MdBlock::Image {
                src: src.clone(),
                alt: alt.clone(),
            };
        }
    }
    MdBlock::Paragraph(inlines)
}

fn extract_plain_text_into(inline: &MdInline, buf: &mut String) {
    match inline {
        MdInline::Text(s) | MdInline::Code(s) => buf.push_str(s),
        MdInline::Strong(c)
        | MdInline::Emphasis(c)
        | MdInline::Strikethrough(c)
        | MdInline::Link { children: c, .. } => {
            for item in c {
                extract_plain_text_into(item, buf);
            }
        }
        MdInline::Image { alt, .. } => buf.push_str(alt),
        MdInline::SoftBreak => buf.push(' '),
        MdInline::HardBreak => buf.push('\n'),
        MdInline::FootnoteRef(r) => {
            buf.push('[');
            buf.push_str(r);
            buf.push(']');
        }
    }
}

/// Fallback parser for `> [!NOTE]` / `> [!WARNING]` style GitHub Alerts if a block quote
/// was not already classified by `pulldown-cmark`.
fn extract_fallback_github_alert(blocks: &mut Vec<MdBlock>) -> Option<MdAlertKind> {
    let first_para = match blocks.first_mut() {
        Some(MdBlock::Paragraph(inlines)) => inlines,
        _ => return None,
    };
    let first_text = match first_para.first_mut() {
        Some(MdInline::Text(s)) => s,
        _ => return None,
    };

    let trimmed = first_text.trim_start();
    let token = trimmed.split_whitespace().next()?;
    let alert_kind = MdAlertKind::from_marker(token)?;

    let rest = trimmed[token.len()..].trim_start_matches(' ');
    if rest.is_empty() {
        first_para.remove(0);
        if matches!(
            first_para.first(),
            Some(MdInline::SoftBreak | MdInline::HardBreak)
        ) {
            first_para.remove(0);
        }
        if first_para.is_empty() {
            blocks.remove(0);
        }
    } else {
        *first_text = rest.to_string();
    }

    Some(alert_kind)
}

fn collect_image_sources(blocks: &[MdBlock], out: &mut Vec<String>) {
    fn visit_inlines(inlines: &[MdInline], out: &mut Vec<String>) {
        for inline in inlines {
            match inline {
                MdInline::Image { src, .. } => out.push(src.clone()),
                MdInline::Strong(c)
                | MdInline::Emphasis(c)
                | MdInline::Strikethrough(c)
                | MdInline::Link { children: c, .. } => visit_inlines(c, out),
                _ => {}
            }
        }
    }

    for block in blocks {
        match block {
            MdBlock::Image { src, .. } => out.push(src.clone()),
            MdBlock::Heading { inlines, .. } | MdBlock::Paragraph(inlines) => {
                visit_inlines(inlines, out);
            }
            MdBlock::BlockQuote { blocks, .. } | MdBlock::FootnoteDefinition { blocks, .. } => {
                collect_image_sources(blocks, out);
            }
            MdBlock::List { items, .. } => {
                for item in items {
                    collect_image_sources(&item.blocks, out);
                }
            }
            MdBlock::Table(table) => {
                for cell in &table.headers {
                    visit_inlines(cell, out);
                }
                for row in &table.rows {
                    for cell in row {
                        visit_inlines(cell, out);
                    }
                }
            }
            MdBlock::CodeBlock { .. } | MdBlock::ThematicBreak => {}
        }
    }
}

struct FlattenedInlines {
    text: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    links: Vec<(Range<usize>, String)>,
    inline_images: Vec<(String, String)>,
}

#[derive(Clone, Default)]
struct InlineStyleCtx {
    bold: bool,
    italic: bool,
    strikethrough: bool,
    code: bool,
    link_dest: Option<String>,
}

fn flatten_inlines(inlines: &[MdInline], palette: &ThemePalette) -> FlattenedInlines {
    let mut text = String::new();
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut links: Vec<(Range<usize>, String)> = Vec::new();
    let mut inline_images: Vec<(String, String)> = Vec::new();

    fn walk(
        inlines: &[MdInline],
        ctx: &InlineStyleCtx,
        palette: &ThemePalette,
        text: &mut String,
        highlights: &mut Vec<(Range<usize>, HighlightStyle)>,
        links: &mut Vec<(Range<usize>, String)>,
        inline_images: &mut Vec<(String, String)>,
    ) {
        for inline in inlines {
            match inline {
                MdInline::Text(s) => {
                    if s.is_empty() {
                        continue;
                    }
                    let start = text.len();
                    text.push_str(s);
                    let end = text.len();
                    push_styled_run(start..end, ctx, palette, highlights, links);
                }
                MdInline::Code(s) => {
                    if s.is_empty() {
                        continue;
                    }
                    let start = text.len();
                    text.push(' ');
                    text.push_str(s);
                    text.push(' ');
                    let end = text.len();
                    let mut code_ctx = ctx.clone();
                    code_ctx.code = true;
                    push_styled_run(start..end, &code_ctx, palette, highlights, links);
                }
                MdInline::Strong(children) => {
                    let mut next = ctx.clone();
                    next.bold = true;
                    walk(children, &next, palette, text, highlights, links, inline_images);
                }
                MdInline::Emphasis(children) => {
                    let mut next = ctx.clone();
                    next.italic = true;
                    walk(children, &next, palette, text, highlights, links, inline_images);
                }
                MdInline::Strikethrough(children) => {
                    let mut next = ctx.clone();
                    next.strikethrough = true;
                    walk(children, &next, palette, text, highlights, links, inline_images);
                }
                MdInline::Link { dest, children, .. } => {
                    let mut next = ctx.clone();
                    next.link_dest = Some(dest.clone());
                    let before = text.len();
                    walk(children, &next, palette, text, highlights, links, inline_images);
                    if text.len() == before && !dest.is_empty() {
                        let start = text.len();
                        text.push_str(dest);
                        let end = text.len();
                        push_styled_run(start..end, &next, palette, highlights, links);
                    }
                }
                MdInline::Image { src, alt } => {
                    inline_images.push((src.clone(), alt.clone()));
                }
                MdInline::SoftBreak => {
                    let start = text.len();
                    text.push(' ');
                    let end = text.len();
                    if ctx.link_dest.is_some() || ctx.strikethrough {
                        push_styled_run(start..end, ctx, palette, highlights, links);
                    }
                }
                MdInline::HardBreak => {
                    text.push('\n');
                }
                MdInline::FootnoteRef(label) => {
                    let start = text.len();
                    text.push('[');
                    text.push_str(label);
                    text.push(']');
                    let end = text.len();
                    let mut ref_ctx = ctx.clone();
                    ref_ctx.code = true;
                    push_styled_run(start..end, &ref_ctx, palette, highlights, links);
                }
            }
        }
    }

    fn push_styled_run(
        range: Range<usize>,
        ctx: &InlineStyleCtx,
        palette: &ThemePalette,
        highlights: &mut Vec<(Range<usize>, HighlightStyle)>,
        links: &mut Vec<(Range<usize>, String)>,
    ) {
        if range.start >= range.end {
            return;
        }
        let mut style = HighlightStyle::default();
        let mut styled = false;

        if ctx.bold {
            style.font_weight = Some(FontWeight::BOLD);
            styled = true;
        }
        if ctx.italic {
            style.font_style = Some(FontStyle::Italic);
            styled = true;
        }
        if ctx.strikethrough {
            style.strikethrough = Some(StrikethroughStyle {
                thickness: px(1.0),
                color: Some(palette.text_muted),
            });
            styled = true;
        }
        if ctx.code {
            style.background_color = Some(palette.surface_bg);
            style.color = Some(if palette.is_dark {
                rgb(0x79c0ff).into()
            } else {
                rgb(0x0550ae).into()
            });
            styled = true;
        }
        if let Some(dest) = &ctx.link_dest {
            style.color = Some(palette.accent);
            style.underline = Some(UnderlineStyle {
                thickness: px(1.0),
                color: Some(palette.accent),
                wavy: false,
            });
            styled = true;
            if let Some((prev_range, prev_dest)) = links.last_mut() {
                if prev_dest == dest && prev_range.end == range.start {
                    prev_range.end = range.end;
                } else {
                    links.push((range.clone(), dest.clone()));
                }
            } else {
                links.push((range.clone(), dest.clone()));
            }
        }

        if styled {
            highlights.push((range, style));
        }
    }

    walk(
        inlines,
        &InlineStyleCtx::default(),
        palette,
        &mut text,
        &mut highlights,
        &mut links,
        &mut inline_images,
    );

    FlattenedInlines {
        text,
        highlights,
        links,
        inline_images,
    }
}

fn parent_dir_of(path: &str) -> Option<&str> {
    Path::new(path)
        .parent()
        .and_then(|p| p.to_str())
        .filter(|s| !s.is_empty())
}

fn dispatch_markdown_link(
    raw_dest: &str,
    current_md_path: &str,
    home_dir: Option<&str>,
    on_open_file: Option<&OpenFileCallback>,
    on_open_url: Option<&OpenUrlCallback>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(action) = resolve_markdown_link(raw_dest, current_md_path, home_dir) else {
        return;
    };
    match action {
        MarkdownLinkAction::OpenUrl(url) => {
            if let Some(cb) = on_open_url {
                cb(url, window, cx);
            }
        }
        MarkdownLinkAction::OpenFile(req) => {
            if let Some(cb) = on_open_file {
                cb(req, window, cx);
            }
        }
        MarkdownLinkAction::IgnoreAnchor => {}
    }
}

/// Resolves a Markdown link target (`http(s)://`, `file:///...#L10-L20`, or relative/absolute file
/// path with optional `:line` / `#L10-L20`) against the current `.md` file's parent directory.
pub(crate) fn resolve_markdown_link(
    raw_dest: &str,
    current_md_path: &str,
    home_dir: Option<&str>,
) -> Option<MarkdownLinkAction> {
    let trimmed = raw_dest.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#') {
        return Some(MarkdownLinkAction::IgnoreAnchor);
    }

    let base_dir = parent_dir_of(current_md_path);

    if let Some(target) = parse_osc8_uri(trimmed) {
        return match target {
            HyperlinkTarget::WebUrl(url) => Some(MarkdownLinkAction::OpenUrl(url)),
            HyperlinkTarget::File {
                path,
                line_start,
                line_end,
                col,
            } => {
                let resolved = resolve_file_path(&path, base_dir, home_dir);
                Some(MarkdownLinkAction::OpenFile(OpenFileRequest::with_lines(
                    resolved, line_start, line_end, col,
                )))
            }
        };
    }

    if trimmed.starts_with("mailto:") {
        return Some(MarkdownLinkAction::OpenUrl(trimmed.to_string()));
    }

    let (raw_path, line_start, line_end, col) = split_path_and_location(trimmed);
    if raw_path.is_empty() {
        return None;
    }
    let resolved = resolve_file_path(&raw_path, base_dir, home_dir);
    Some(MarkdownLinkAction::OpenFile(OpenFileRequest::with_lines(
        resolved, line_start, line_end, col,
    )))
}

/// Resolves a local or SSH-remote Markdown image `src` path against the `.md` file's directory.
pub(crate) fn resolve_markdown_image_path(
    raw_src: &str,
    current_md_path: &str,
    home_dir: Option<&str>,
) -> String {
    let trimmed = raw_src.trim();
    let base_dir = parent_dir_of(current_md_path);

    if let Some(HyperlinkTarget::File { path, .. }) = parse_osc8_uri(trimmed) {
        return resolve_file_path(&path, base_dir, home_dir);
    }

    resolve_file_path(trimmed, base_dir, home_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_alerts_all_five_variants() {
        let md = "\
> [!NOTE]
> Useful context here.

> [!TIP]
> Helpful shortcut.

> [!IMPORTANT]
> Essential constraint.

> [!WARNING]
> Watch out for edge cases.

> [!CAUTION]
> High risk action.
";
        let blocks = parse_markdown_blocks(md);
        let kinds: Vec<Option<MdAlertKind>> = blocks
            .iter()
            .filter_map(|b| match b {
                MdBlock::BlockQuote { alert, .. } => Some(*alert),
                _ => None,
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                Some(MdAlertKind::Note),
                Some(MdAlertKind::Tip),
                Some(MdAlertKind::Important),
                Some(MdAlertKind::Warning),
                Some(MdAlertKind::Caution),
            ]
        );
    }

    #[test]
    fn parses_mermaid_code_block_with_v1_fallback_flag() {
        let md = "\
```mermaid
flowchart TD
    A[Client] --> B[HostBackend]
```

```rust
fn hello() {}
```
";
        let blocks = parse_markdown_blocks(md);
        assert_eq!(blocks.len(), 2);
        match &blocks[0] {
            MdBlock::CodeBlock {
                lang,
                is_mermaid,
                code,
                ..
            } => {
                assert_eq!(lang.as_deref(), Some("mermaid"));
                assert!(*is_mermaid);
                assert!(code.contains("flowchart TD"));
            }
            other => panic!("expected mermaid CodeBlock, got {other:?}"),
        }
        match &blocks[1] {
            MdBlock::CodeBlock {
                lang, is_mermaid, ..
            } => {
                assert_eq!(lang.as_deref(), Some("rust"));
                assert!(!*is_mermaid);
            }
            other => panic!("expected rust CodeBlock, got {other:?}"),
        }
    }

    #[test]
    fn parses_gfm_table_alignments_and_task_lists() {
        let md = "\
| Feature | Status | Score |
| :--- | :---: | ---: |
| Viewer | Done | 100 |

- [x] Finished item
- [ ] Pending item
";
        let blocks = parse_markdown_blocks(md);
        assert_eq!(blocks.len(), 2);

        match &blocks[0] {
            MdBlock::Table(table) => {
                assert_eq!(
                    table.alignments,
                    vec![MdAlignment::Left, MdAlignment::Center, MdAlignment::Right]
                );
                assert_eq!(table.headers.len(), 3);
                assert_eq!(table.rows.len(), 1);
                assert_eq!(table.rows[0].len(), 3);
            }
            other => panic!("expected Table, got {other:?}"),
        }

        match &blocks[1] {
            MdBlock::List {
                ordered_start,
                items,
            } => {
                assert_eq!(*ordered_start, None);
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].checked, Some(true));
                assert_eq!(items[1].checked, Some(false));
            }
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn resolves_markdown_file_uri_relative_and_web_links() {
        let md_path = "/Users/dev/project/docs/plan.md";
        let home = Some("/Users/dev");

        // file:// URI with line range
        assert_eq!(
            resolve_markdown_link("file:///Users/dev/project/src/main.rs#L10-L20", md_path, home),
            Some(MarkdownLinkAction::OpenFile(OpenFileRequest::with_lines(
                "/Users/dev/project/src/main.rs",
                Some(10),
                Some(20),
                None,
            )))
        );

        // Relative path with :line:col
        assert_eq!(
            resolve_markdown_link("../src/lib.rs:42:5", md_path, home),
            Some(MarkdownLinkAction::OpenFile(OpenFileRequest::with_lines(
                "/Users/dev/project/src/lib.rs",
                Some(42),
                None,
                Some(5),
            )))
        );

        // Web URL
        assert_eq!(
            resolve_markdown_link("https://example.com/docs", md_path, home),
            Some(MarkdownLinkAction::OpenUrl(
                "https://example.com/docs".to_string()
            ))
        );

        // Relative image path for both local and SSH remote paths
        assert_eq!(
            resolve_markdown_image_path("./images/arch.png", "/home/ubuntu/repo/docs/spec.md", Some("/home/ubuntu")),
            "/home/ubuntu/repo/docs/images/arch.png"
        );
    }

    #[test]
    fn flattens_styled_links_and_collects_nested_images() {
        let md = "\
See [**main.rs**](file:///repo/src/main.rs#L10-L20) and `inline_code`.

![Architecture](./diagrams/arch.png)
";
        let blocks = parse_markdown_blocks(md);
        assert_eq!(blocks.len(), 2);

        let palette = ThemePalette::dark();
        if let MdBlock::Paragraph(inlines) = &blocks[0] {
            let flat = flatten_inlines(inlines, &palette);
            assert_eq!(flat.links.len(), 1);
            assert_eq!(flat.links[0].1, "file:///repo/src/main.rs#L10-L20");
            assert_eq!(&flat.text[flat.links[0].0.clone()], "main.rs");
            // Ensure highlight ranges are sorted and non-overlapping.
            let mut prev_end = 0;
            for (r, _) in &flat.highlights {
                assert!(r.start >= prev_end);
                assert!(r.start < r.end);
                prev_end = r.end;
            }
        } else {
            panic!("expected paragraph");
        }

        let mut images = Vec::new();
        collect_image_sources(&blocks, &mut images);
        assert_eq!(images, vec!["./diagrams/arch.png".to_string()]);
    }

    #[test]
    fn html_path_detection_and_html_block_parsing() {
        assert!(is_html_path("/tmp/index.html"));
        assert!(is_html_path("/tmp/PAGE.HTM"));
        assert!(!is_html_path("/tmp/README.md"));

        let html = r#"<!DOCTYPE html>
<html>
<head>
  <title>Ignored Head Title</title>
  <style>body { color: red; }</style>
  <script>console.log("skip me");</script>
</head>
<body>
  <!-- comment should be ignored -->
  <h1>Hello &amp; Welcome</h1>
  <p>Visit <a href="https://example.com">Example</a> &mdash; <strong>bold</strong> and <code>code</code>.</p>
  <ul><li>Item 1</li><li>Item 2</li></ul>
  <pre><code class="language-rust">fn main() {}</code></pre>
  <table>
    <thead><tr><th>Col A</th><th>Col B</th></tr></thead>
    <tbody><tr><td>1</td><td>2</td></tr></tbody>
  </table>
  <img src="./shot.png" alt="Shot" />
</body>
</html>"#;

        let blocks = parse_html_blocks(html);
        assert!(matches!(blocks.first(), Some(MdBlock::Heading { level: 1, .. })));
        assert!(blocks.iter().any(|b| matches!(
            b,
            MdBlock::CodeBlock { lang: Some(l), code, .. } if l == "rust" && code == "fn main() {}"
        )));
        assert!(blocks.iter().any(|b| matches!(b, MdBlock::List { ordered_start: None, items } if items.len() == 2)));
        assert!(blocks.iter().any(|b| matches!(b, MdBlock::Table(t) if t.headers.len() == 2 && t.rows.len() == 1)));

        let mut images = Vec::new();
        collect_image_sources(&blocks, &mut images);
        assert_eq!(images, vec!["./shot.png".to_string()]);
    }
}
