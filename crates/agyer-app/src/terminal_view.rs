use std::collections::HashSet;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agyer_core::agy_cli::extract_brain_conversation_id;
use agyer_core::backend::{HostId, PtyControl, PtyHandle};
use agyer_core::config::TerminalConfig;
use agyer_core::hyperlink::{
    detect_hyperlinks, parse_osc8_uri, resolve_file_path, HyperlinkTarget,
};
use alacritty_terminal::event::{Event as TermEvent, EventListener, WindowSize as TermWindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as TermPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::{Cell, Flags as CellFlags};
use alacritty_terminal::term::{Config as AlacrittyConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::{
    ClearMode, Color as AnsiColor, CursorShape, Handler as AnsiHandler, NamedColor,
    Processor as AnsiProcessor, Rgb,
};
use gpui::prelude::FluentBuilder;
use gpui::{
    div, fill, outline, point, px, quad, rgb, rgba, size, AnyElement, App, BorderStyle, Bounds,
    ClipboardItem, Context, CursorStyle, Element, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, FocusHandle, Focusable, Font, FontFeatures, FontStyle, FontWeight,
    GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, InteractiveElement,
    IntoElement, KeyDownEvent, Keystroke, LayoutId, Modifiers, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, Rgba,
    ScrollDelta, ScrollWheelEvent, SharedString, StrikethroughStyle, Style, Styled, Task, TextRun,
    UTF16Selection, UnderlineStyle, Window,
};

use crate::app_types::{
    ClearTerminal, FindInActiveView, OpenFileCallback, OpenFileRequest, OpenUrlCallback,
    TerminalId, TerminalTab, TerminalTabPrev,
};
use crate::theme::ThemePalette;

const PADDING_X: f32 = 8.0;
const PADDING_Y: f32 = 6.0;
const DEFAULT_COLS: usize = 80;
const DEFAULT_ROWS: usize = 24;
const FRAME_COALESCE_INTERVAL: Duration = Duration::from_millis(8);
const MAX_BATCH_BYTES: usize = 512 * 1024;
const OSC8_TAIL_CAP: usize = 2048;

pub type TitleChangedCallback = Arc<dyn Fn(String, &mut App) + Send + Sync>;
pub type BrainIdDetectedCallback = Arc<dyn Fn(String, &mut App) + Send + Sync>;
pub type PtyExitedCallback = Arc<dyn Fn(&mut App) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TermSize {
    columns: usize,
    screen_lines: usize,
}

impl TermSize {
    fn new(columns: usize, screen_lines: usize) -> Self {
        Self {
            columns: columns.max(2),
            screen_lines: screen_lines.max(1),
        }
    }
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.screen_lines
    }

    fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

#[derive(Clone, Default)]
struct TermEventProxy {
    events: Arc<Mutex<Vec<TermEvent>>>,
}

impl TermEventProxy {
    fn drain(&self) -> Vec<TermEvent> {
        let mut guard = self.events.lock().expect("terminal event proxy lock");
        std::mem::take(&mut *guard)
    }
}

impl EventListener for TermEventProxy {
    fn send_event(&self, event: TermEvent) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(event);
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CellMetrics {
    cell_width: f32,
    cell_height: f32,
    font_size: f32,
}

impl CellMetrics {
    fn default_for(config: &TerminalConfig) -> Self {
        let font_size = config.font_size.clamp(10.0, 24.0);
        let cell_width = (font_size * 0.6).max(4.0);
        let cell_height = (font_size * config.line_height.clamp(1.0, 2.5))
            .ceil()
            .max(font_size + 2.0);
        Self {
            cell_width,
            cell_height,
            font_size,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchMatch {
    line: Line,
    start_col: usize,
    end_col: usize,
}

#[derive(Debug, Clone)]
struct HoveredHyperlink {
    viewport_row: usize,
    start_col: usize,
    end_col: usize,
    target: HyperlinkTarget,
    tooltip: String,
    anchor_pos: Point<Pixels>,
}

/// Full iTerm2-grade GPUI Metal terminal shared by Tab 1 (primary `agy` terminal) and manual tabs.
pub struct TerminalView {
    id: TerminalId,
    #[allow(dead_code)]
    is_primary: bool,
    host_id: HostId,
    config: TerminalConfig,
    palette: ThemePalette,
    cwd_hint: Option<String>,
    home_dir_hint: Option<String>,
    pty_control: Option<Arc<dyn PtyControl>>,
    pty_reader_task: Option<Task<()>>,
    on_open_file: Option<OpenFileCallback>,
    on_open_url: Option<OpenUrlCallback>,
    on_title_changed: Option<TitleChangedCallback>,
    on_brain_id_detected: Option<BrainIdDetectedCallback>,
    on_pty_exited: Option<PtyExitedCallback>,
    focus_handle: FocusHandle,

    // Terminal state machine
    term: Term<TermEventProxy>,
    event_proxy: TermEventProxy,
    parser: AnsiProcessor,
    terminal_title: Option<String>,
    last_cols: u16,
    last_rows: u16,

    // Font & layout metrics
    resolved_font_family: Option<SharedString>,
    metrics: CellMetrics,
    last_grid_bounds: Bounds<Pixels>,

    // Mouse / selection / smooth scroll state
    selecting: bool,
    block_selecting: bool,
    mouse_button_down: Option<MouseButton>,
    last_mouse_cell: Option<(usize, usize)>,
    last_mouse_pos: Option<Point<Pixels>>,
    scroll_pixel_accum: f32,
    cmd_held: bool,
    alt_held: bool,
    hovered_link: Option<HoveredHyperlink>,

    // IME composition state (shared cleanly between terminal & search bar)
    ime_marked_text: String,
    ime_marked_selected_range: Option<Range<usize>>,

    // Cmd+F search overlay state
    search_open: bool,
    search_focused: bool,
    search_query: String,
    search_case_sensitive: bool,
    search_matches: Vec<SearchMatch>,
    search_active_index: usize,
    search_marked_range: Option<Range<usize>>,

    // Focus tracking for Focus In/Out reporting
    was_focused: bool,

    // OSC 8 brain UUID scanner state
    osc8_scan_tail: Vec<u8>,
    reported_brain_ids: HashSet<String>,
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        self.pty_reader_task.take();
        if let Some(ctrl) = self.pty_control.take() {
            let _ = ctrl.kill();
        }
    }
}

impl TerminalView {
    pub fn new(
        id: TerminalId,
        is_primary: bool,
        host_id: HostId,
        config: TerminalConfig,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Self {
        let event_proxy = TermEventProxy::default();
        let term_config = AlacrittyConfig {
            scrolling_history: config.scrollback_lines,
            ..Default::default()
        };
        let initial_size = TermSize::new(DEFAULT_COLS, DEFAULT_ROWS);
        let term = Term::new(term_config, &initial_size, event_proxy.clone());
        let metrics = CellMetrics::default_for(&config);

        Self {
            id,
            is_primary,
            host_id,
            config,
            palette,
            cwd_hint: None,
            home_dir_hint: dirs::home_dir().and_then(|p| p.to_str().map(str::to_string)),
            pty_control: None,
            pty_reader_task: None,
            on_open_file: None,
            on_open_url: None,
            on_title_changed: None,
            on_brain_id_detected: None,
            on_pty_exited: None,
            focus_handle: cx.focus_handle(),
            term,
            event_proxy,
            parser: AnsiProcessor::new(),
            terminal_title: None,
            last_cols: DEFAULT_COLS as u16,
            last_rows: DEFAULT_ROWS as u16,
            resolved_font_family: None,
            metrics,
            last_grid_bounds: Bounds::default(),
            selecting: false,
            block_selecting: false,
            mouse_button_down: None,
            last_mouse_cell: None,
            last_mouse_pos: None,
            scroll_pixel_accum: 0.0,
            cmd_held: false,
            alt_held: false,
            hovered_link: None,
            ime_marked_text: String::new(),
            ime_marked_selected_range: None,
            search_open: false,
            search_focused: false,
            search_query: String::new(),
            search_case_sensitive: false,
            search_matches: Vec::new(),
            search_active_index: 0,
            search_marked_range: None,
            was_focused: false,
            osc8_scan_tail: Vec::new(),
            reported_brain_ids: HashSet::new(),
        }
    }

    #[allow(dead_code)]
    pub fn terminal_id(&self) -> TerminalId {
        self.id
    }

    #[allow(dead_code)]
    pub fn is_primary(&self) -> bool {
        self.is_primary
    }

    #[allow(dead_code)]
    pub fn host_id(&self) -> &HostId {
        &self.host_id
    }

    pub fn set_host_id(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        self.host_id = host_id;
        self.hovered_link = None;
        self.reported_brain_ids.clear();
        cx.notify();
    }

    pub fn set_palette(&mut self, palette: ThemePalette, cx: &mut Context<Self>) {
        self.palette = palette;
        cx.notify();
    }

    /// Updates font family/size/line-height at runtime and invalidates cached font metrics so
    /// the next prepaint/layout pass re-measures cells and syncs PTY dimensions.
    pub fn set_font_config(
        &mut self,
        font_family: impl Into<String>,
        font_size: f32,
        line_height: f32,
        cx: &mut Context<Self>,
    ) {
        self.config.font_family = font_family.into();
        self.config.font_size = font_size.clamp(10.0, 24.0);
        self.config.line_height = line_height.clamp(1.0, 2.5);
        self.resolved_font_family = None;
        self.metrics = CellMetrics::default_for(&self.config);
        cx.notify();
    }

    pub fn set_cwd_hint(&mut self, cwd: Option<String>) {
        self.cwd_hint = cwd;
    }

    pub fn set_home_dir_hint(&mut self, home_dir: Option<String>) {
        self.home_dir_hint = home_dir;
    }

    pub fn set_on_open_file(&mut self, cb: OpenFileCallback) {
        self.on_open_file = Some(cb);
    }

    pub fn set_on_open_url(&mut self, cb: OpenUrlCallback) {
        self.on_open_url = Some(cb);
    }

    #[allow(dead_code)]
    pub fn set_on_title_changed(&mut self, cb: TitleChangedCallback) {
        self.on_title_changed = Some(cb);
    }

    pub fn set_on_brain_id_detected(&mut self, cb: BrainIdDetectedCallback) {
        self.on_brain_id_detected = Some(cb);
    }

    pub fn set_on_pty_exited(&mut self, cb: PtyExitedCallback) {
        self.on_pty_exited = Some(cb);
    }

    #[allow(dead_code)]
    pub fn terminal_title(&self) -> Option<&str> {
        self.terminal_title.as_deref()
    }

    pub fn current_dimensions(&self) -> (u16, u16) {
        (self.last_cols, self.last_rows)
    }

    #[allow(dead_code)]
    pub fn is_pty_alive(&self) -> bool {
        self.pty_control
            .as_ref()
            .map(|c| c.is_alive())
            .unwrap_or(false)
    }

    #[allow(dead_code)]
    pub fn is_search_open(&self) -> bool {
        self.search_open
    }

    /// Attaches a live PTY handle from `HostBackend::spawn_shell_pty` and spawns the batched
    /// frame-coalescing output consumer task.
    pub fn attach_pty(&mut self, pty: PtyHandle, cx: &mut Context<Self>) {
        self.pty_reader_task.take();
        if let Some(old) = self.pty_control.replace(pty.control) {
            let _ = old.kill();
        }
        // Immediately sync PTY dimensions with our current layout.
        if let Some(ctrl) = &self.pty_control {
            let _ = ctrl.resize(self.last_cols, self.last_rows);
        }

        let mut output_rx = pty.output_rx;
        let bg = cx.background_executor().clone();
        self.pty_reader_task = Some(cx.spawn(async move |weak_view, cx| {
            let mut last_flush = Instant::now() - FRAME_COALESCE_INTERVAL;
            let mut batch: Vec<u8> = Vec::with_capacity(16 * 1024);

            loop {
                let Some(first) = output_rx.recv().await else {
                    let _ = weak_view.update(cx, |view, cx| {
                        if let Some(cb) = view.on_pty_exited.clone() {
                            cb(cx);
                        }
                        cx.notify();
                    });
                    break;
                };

                batch.clear();
                batch.extend_from_slice(&first);

                // Drain immediately available chunks without blocking.
                while batch.len() < MAX_BATCH_BYTES {
                    match output_rx.try_recv() {
                        Ok(chunk) => batch.extend_from_slice(&chunk),
                        Err(_) => break,
                    }
                }

                // Coalesce sustained output bursts (~120fps ceiling) while preserving sub-ms
                // latency for interactive keystrokes.
                let elapsed = last_flush.elapsed();
                if elapsed < FRAME_COALESCE_INTERVAL && batch.len() < MAX_BATCH_BYTES {
                    bg.timer(FRAME_COALESCE_INTERVAL - elapsed).await;
                    while batch.len() < MAX_BATCH_BYTES {
                        match output_rx.try_recv() {
                            Ok(chunk) => batch.extend_from_slice(&chunk),
                            Err(_) => break,
                        }
                    }
                }

                last_flush = Instant::now();
                let to_process = std::mem::take(&mut batch);
                let alive = weak_view
                    .update(cx, |view, cx| {
                        view.process_pty_output(&to_process, cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        }));

        cx.notify();
    }

    /// Writes raw bytes directly into the attached PTY.
    pub fn write_bytes(&self, data: &[u8]) -> agyer_core::backend::Result<()> {
        if let Some(ctrl) = &self.pty_control {
            ctrl.write(data)
        } else {
            Ok(())
        }
    }

    /// Sends a shell command line (followed by newline) into the attached PTY.
    pub fn write_command(&self, command_line: &str) -> agyer_core::backend::Result<()> {
        if let Some(ctrl) = &self.pty_control {
            let mut bytes = command_line.as_bytes().to_vec();
            if !bytes.ends_with(b"\n") {
                bytes.push(b'\n');
            }
            ctrl.write(&bytes)
        } else {
            Ok(())
        }
    }

    /// Sends Ctrl+C (`0x03`) interrupt to the attached PTY.
    pub fn send_interrupt(&self) -> agyer_core::backend::Result<()> {
        self.write_bytes(&[0x03])
    }

    /// Returns true if a foreground process (e.g. `agy` or long-running CLI) is active in this PTY.
    pub fn has_foreground_process(&self) -> bool {
        self.pty_control
            .as_ref()
            .map(|c| c.has_foreground_process())
            .unwrap_or(false)
    }

    pub fn kill_pty(&mut self) {
        self.pty_reader_task.take();
        if let Some(ctrl) = self.pty_control.take() {
            let _ = ctrl.kill();
        }
    }

    /// Resets the terminal screen & scrollback buffer (useful when switching hosts or reconnecting).
    pub fn reset_terminal(&mut self, cx: &mut Context<Self>) {
        let term_config = AlacrittyConfig {
            scrolling_history: self.config.scrollback_lines,
            ..Default::default()
        };
        let dims = TermSize::new(self.last_cols as usize, self.last_rows as usize);
        self.term = Term::new(term_config, &dims, self.event_proxy.clone());
        self.parser = AnsiProcessor::new();
        self.terminal_title = None;
        self.hovered_link = None;
        self.search_matches.clear();
        self.search_active_index = 0;
        self.osc8_scan_tail.clear();
        self.reported_brain_ids.clear();
        cx.notify();
    }

    /// Clears scrollback + screen (`Cmd+K`) and requests prompt redraw from shell if alive.
    pub fn clear_screen(&mut self, cx: &mut Context<Self>) {
        self.term.selection = None;
        self.term.scroll_display(Scroll::Bottom);
        self.term.clear_screen(ClearMode::Saved);
        self.term.clear_screen(ClearMode::All);
        if self.is_pty_alive() && !self.term.mode().contains(TermMode::ALT_SCREEN) {
            // Send Ctrl+L so interactive shells immediately redraw the prompt cleanly.
            let _ = self.write_bytes(&[0x0c]);
        }
        if self.search_open {
            self.recompute_search_matches();
        }
        cx.notify();
    }

    #[allow(dead_code)]
    pub fn toggle_search(&mut self, cx: &mut Context<Self>) {
        if self.search_open {
            self.close_search(cx);
        } else {
            self.open_search(cx);
        }
    }

    pub fn open_search(&mut self, cx: &mut Context<Self>) {
        self.search_open = true;
        self.search_focused = true;
        self.ime_marked_text.clear();
        self.ime_marked_selected_range = None;
        self.recompute_search_matches();
        cx.notify();
    }

    pub fn close_search(&mut self, cx: &mut Context<Self>) {
        self.search_open = false;
        self.search_focused = false;
        self.search_marked_range = None;
        self.search_matches.clear();
        self.search_active_index = 0;
        cx.notify();
    }

    /// Feeds raw PTY output bytes into the `alacritty_terminal` state machine and drains events.
    fn process_pty_output(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if bytes.is_empty() {
            return;
        }

        // Scan raw bytes for OSC 8 `brain/<uuid>` URIs before scrollback could discard them.
        if self.on_brain_id_detected.is_some() {
            let detected = scan_osc8_brain_ids(bytes, &mut self.osc8_scan_tail);
            for id in detected {
                if self.reported_brain_ids.insert(id.clone()) {
                    if let Some(cb) = self.on_brain_id_detected.clone() {
                        cb(id, cx);
                    }
                }
            }
        }

        self.parser.advance(&mut self.term, bytes);
        self.drain_terminal_events(cx);

        if self.search_open && !self.search_query.is_empty() {
            self.recompute_search_matches();
        }
        if self.cmd_held {
            if let Some(pos) = self.last_mouse_pos {
                self.update_hovered_hyperlink(pos);
            }
        }

        cx.notify();
    }

    fn drain_terminal_events(&mut self, cx: &mut Context<Self>) {
        for event in self.event_proxy.drain() {
            match event {
                TermEvent::Title(title) => {
                    self.terminal_title = Some(title.clone());
                    if let Some(cb) = self.on_title_changed.clone() {
                        cb(title, cx);
                    }
                }
                TermEvent::ResetTitle => {
                    self.terminal_title = None;
                    if let Some(cb) = self.on_title_changed.clone() {
                        cb(String::new(), cx);
                    }
                }
                TermEvent::PtyWrite(text) => {
                    let _ = self.write_bytes(text.as_bytes());
                }
                TermEvent::ColorRequest(index, formatter) => {
                    let rgb = self.color_for_osc_index(index);
                    let reply = formatter(rgb);
                    let _ = self.write_bytes(reply.as_bytes());
                }
                TermEvent::TextAreaSizeRequest(formatter) => {
                    let ws = TermWindowSize {
                        num_lines: self.last_rows,
                        num_cols: self.last_cols,
                        cell_width: self.metrics.cell_width.round().max(1.0) as u16,
                        cell_height: self.metrics.cell_height.round().max(1.0) as u16,
                    };
                    let reply = formatter(ws);
                    let _ = self.write_bytes(reply.as_bytes());
                }
                TermEvent::ClipboardStore(_, text) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                TermEvent::ClipboardLoad(_, formatter) => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        let reply = formatter(&text);
                        let _ = self.write_bytes(reply.as_bytes());
                    }
                }
                TermEvent::Bell
                | TermEvent::Wakeup
                | TermEvent::MouseCursorDirty
                | TermEvent::CursorBlinkingChange
                | TermEvent::Exit
                | TermEvent::ChildExit(_) => {}
            }
        }
    }

    fn color_for_osc_index(&self, index: usize) -> Rgb {
        let hsla = match index {
            0..=15 => self.palette.ansi[index],
            16..=255 => xterm_256_color(index as u8, &self.palette),
            256 => self.palette.terminal_fg,
            257 => self.palette.terminal_bg,
            258 => self.palette.terminal_cursor,
            _ => self.palette.terminal_fg,
        };
        hsla_to_vte_rgb(hsla)
    }

    fn resolve_font_family(&mut self, window: &Window) -> SharedString {
        if let Some(cached) = &self.resolved_font_family {
            return cached.clone();
        }
        let available = window.text_system().all_font_names();
        let candidates = [
            self.config.font_family.as_str(),
            "JetBrains Mono",
            "SF Mono",
            "Menlo",
            "Monaco",
            "Courier New",
        ];
        let chosen = candidates
            .iter()
            .find(|name| !name.is_empty() && available.iter().any(|a| a.eq_ignore_ascii_case(name)))
            .copied()
            .unwrap_or("Menlo");
        let shared: SharedString = chosen.to_string().into();
        self.resolved_font_family = Some(shared.clone());
        shared
    }

    fn make_font(&self, family: SharedString, bold: bool, italic: bool) -> Font {
        let features = if self.config.ligatures {
            FontFeatures::default()
        } else {
            FontFeatures::disable_ligatures()
        };
        Font {
            family,
            features,
            fallbacks: None,
            weight: if bold {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            },
            style: if italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
        }
    }

    fn sync_layout_and_resize(&mut self, bounds: Bounds<Pixels>, window: &Window) {
        self.last_grid_bounds = bounds;

        let family = self.resolve_font_family(window);
        let base_font = self.make_font(family, false, false);
        let font_size = self.config.font_size.clamp(10.0, 24.0);
        let text_system = window.text_system();
        let font_id = text_system.resolve_font(&base_font);
        let cell_width = text_system
            .advance(font_id, px(font_size), 'm')
            .map(|s| f32::from(s.width))
            .ok()
            .filter(|w| *w > 1.0 && w.is_finite())
            .unwrap_or(font_size * 0.6);
        let cell_height = (font_size * self.config.line_height.clamp(1.0, 2.5))
            .ceil()
            .max(font_size + 2.0);
        self.metrics = CellMetrics {
            cell_width,
            cell_height,
            font_size,
        };

        let inner_w = (f32::from(bounds.size.width) - 2.0 * PADDING_X).max(cell_width * 2.0);
        let inner_h = (f32::from(bounds.size.height) - 2.0 * PADDING_Y).max(cell_height);
        let cols = (inner_w / cell_width).floor().clamp(2.0, 1000.0) as u16;
        let rows = (inner_h / cell_height).floor().clamp(1.0, 500.0) as u16;

        if cols != self.last_cols || rows != self.last_rows {
            self.last_cols = cols;
            self.last_rows = rows;
            self.term
                .resize(TermSize::new(cols as usize, rows as usize));
            if let Some(ctrl) = &self.pty_control {
                let _ = ctrl.resize(cols, rows);
            }
            if self.search_open && !self.search_query.is_empty() {
                self.recompute_search_matches();
            }
        }
    }

    fn sync_focus_state(&mut self, is_focused: bool) {
        self.term.is_focused = is_focused;
        if is_focused != self.was_focused {
            self.was_focused = is_focused;
            if self.term.mode().contains(TermMode::FOCUS_IN_OUT) {
                let seq = if is_focused { b"\x1b[I" } else { b"\x1b[O" };
                let _ = self.write_bytes(seq);
            }
        }
    }

    /// Maps window coordinates to `(viewport_row, col, Side)`.
    fn pixel_to_cell(&self, pos: Point<Pixels>) -> Option<(usize, usize, Side)> {
        let b = self.last_grid_bounds;
        if f32::from(b.size.width) <= 0.0 || f32::from(b.size.height) <= 0.0 {
            return None;
        }
        let local_x = f32::from(pos.x - b.origin.x) - PADDING_X;
        let local_y = f32::from(pos.y - b.origin.y) - PADDING_Y;

        let cols = self.term.columns();
        let rows = self.term.screen_lines();
        if cols == 0 || rows == 0 {
            return None;
        }

        let col_f = (local_x / self.metrics.cell_width).clamp(0.0, (cols - 1) as f32 + 0.999);
        let row_f = (local_y / self.metrics.cell_height).clamp(0.0, (rows - 1) as f32 + 0.999);
        let col = (col_f.floor() as usize).min(cols - 1);
        let row = (row_f.floor() as usize).min(rows - 1);
        let side = if (col_f - col as f32) < 0.5 {
            Side::Left
        } else {
            Side::Right
        };
        Some((row, col, side))
    }

    fn viewport_to_grid_point(&self, viewport_row: usize, col: usize) -> TermPoint {
        let display_offset = self.term.grid().display_offset() as i32;
        TermPoint::new(Line(viewport_row as i32 - display_offset), Column(col))
    }

    fn send_input_bytes(&mut self, data: &[u8], cx: &mut Context<Self>) {
        if data.is_empty() {
            return;
        }
        self.term.selection = None;
        if self.term.grid().display_offset() != 0 {
            self.term.scroll_display(Scroll::Bottom);
        }
        let _ = self.write_bytes(data);
        cx.notify();
    }

    pub fn selected_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|s| !s.is_empty())
    }

    pub fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        let bytes = encode_paste(text, self.term.mode().contains(TermMode::BRACKETED_PASTE));
        self.send_input_bytes(&bytes, cx);
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(selected) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected));
            return true;
        }
        false
    }

    fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        self.paste_text(&text, cx);
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        self.cmd_held = ks.modifiers.platform;

        // If search bar has focus, handle search-specific controls here and let printable text
        // pass through to macOS IME (`EntityInputHandler`).
        if self.search_open && self.search_focused {
            self.handle_search_key_down(event, window, cx);
            return;
        }

        // Handle macOS Command shortcuts scoped to the terminal.
        if ks.modifiers.platform && !ks.modifiers.control && !ks.modifiers.alt {
            match ks.key.as_str() {
                "c" if !ks.modifiers.shift => {
                    if self.copy_selection(cx) {
                        cx.stop_propagation();
                    }
                    return;
                }
                "v" if !ks.modifiers.shift => {
                    self.paste_from_clipboard(cx);
                    cx.stop_propagation();
                    return;
                }
                "k" if !ks.modifiers.shift => {
                    self.clear_screen(cx);
                    cx.stop_propagation();
                    return;
                }
                "f" if !ks.modifiers.shift => {
                    self.open_search(cx);
                    cx.stop_propagation();
                    return;
                }
                "left" if !ks.modifiers.shift => {
                    self.send_input_bytes(b"\x01", cx);
                    cx.stop_propagation();
                    return;
                }
                "right" if !ks.modifiers.shift => {
                    self.send_input_bytes(b"\x05", cx);
                    cx.stop_propagation();
                    return;
                }
                "backspace" if !ks.modifiers.shift => {
                    self.send_input_bytes(b"\x15", cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {
                    // Let Cmd+1..9, Cmd+T, Cmd+W, Cmd+B, Cmd+N, Cmd+Shift+E, Cmd+Shift+F bubble up.
                    return;
                }
            }
        }

        // While IME composition is active, let macOS IME handle keys cleanly.
        if !self.ime_marked_text.is_empty() {
            return;
        }

        let mode = *self.term.mode();

        // Shift+PageUp / PageDown / Home / End scroll scrollback history when not in alt screen.
        if ks.modifiers.shift
            && !ks.modifiers.control
            && !ks.modifiers.alt
            && !ks.modifiers.platform
            && !mode.contains(TermMode::ALT_SCREEN)
        {
            match ks.key.as_str() {
                "pageup" => {
                    self.term.scroll_display(Scroll::PageUp);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                "pagedown" => {
                    self.term.scroll_display(Scroll::PageDown);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                "home" => {
                    self.term.scroll_display(Scroll::Top);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                "end" => {
                    self.term.scroll_display(Scroll::Bottom);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                _ => {}
            }
        }

        if let Some(encoded) = encode_terminal_keystroke(ks, mode) {
            self.send_input_bytes(&encoded, cx);
            cx.stop_propagation();
        }
        // IMPORTANT: Ordinary printable characters without Ctrl/Alt/Cmd are intentionally NOT
        // stopped here so GPUI dispatches them through macOS `NSTextInputContext` (enabling
        // full CJK IME composition as well as direct ASCII insertion via `replace_text_in_range`).
    }

    fn handle_search_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        if ks.modifiers.platform && !ks.modifiers.control && !ks.modifiers.alt {
            match ks.key.as_str() {
                "f" if !ks.modifiers.shift => {
                    self.close_search(cx);
                    window.focus(&self.focus_handle);
                    cx.stop_propagation();
                    return;
                }
                "v" if !ks.modifiers.shift => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                        let first_line = text.lines().next().unwrap_or("");
                        self.search_query.push_str(first_line);
                        self.recompute_search_matches();
                        self.jump_to_active_search_match();
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                "c" if !ks.modifiers.shift => {
                    if !self.search_query.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(self.search_query.clone()));
                    }
                    cx.stop_propagation();
                    return;
                }
                "backspace" => {
                    self.search_query.clear();
                    self.recompute_search_matches();
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                _ => return,
            }
        }

        if self.search_marked_range.is_some() {
            return;
        }

        match ks.key.as_str() {
            "escape" => {
                self.close_search(cx);
                window.focus(&self.focus_handle);
                cx.stop_propagation();
            }
            "enter" => {
                if ks.modifiers.shift {
                    self.prev_search_match(cx);
                } else {
                    self.next_search_match(cx);
                }
                cx.stop_propagation();
            }
            "backspace" => {
                self.search_query.pop();
                self.recompute_search_matches();
                self.jump_to_active_search_match();
                cx.notify();
                cx.stop_propagation();
            }
            _ => {
                // Printable keys go to `EntityInputHandler` so Chinese IME works in search too.
            }
        }
    }

    fn handle_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        let new_cmd = event.modifiers.platform;
        if new_cmd != self.cmd_held {
            self.cmd_held = new_cmd;
            if self.cmd_held {
                if let Some(pos) = self.last_mouse_pos {
                    self.update_hovered_hyperlink(pos);
                }
            } else {
                self.hovered_link = None;
            }
            changed = true;
        }
        let new_alt = event.modifiers.alt;
        if new_alt != self.alt_held {
            self.alt_held = new_alt;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn should_report_mouse(&self, modifiers: Modifiers) -> bool {
        self.term.mode().intersects(TermMode::MOUSE_MODE)
            && !modifiers.shift
            && !modifiers.alt
            && !modifiers.platform
    }

    fn report_mouse_event(
        &self,
        button_code: u8,
        col: usize,
        viewport_row: usize,
        pressed: bool,
        modifiers: Modifiers,
    ) {
        let mode = *self.term.mode();
        let bytes = encode_mouse_report(button_code, col, viewport_row, pressed, modifiers, mode);
        if !bytes.is_empty() {
            let _ = self.write_bytes(&bytes);
        }
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle);
        self.search_focused = false;
        self.cmd_held = event.modifiers.platform;
        self.alt_held = event.modifiers.alt;
        self.last_mouse_pos = Some(event.position);

        let Some((row, col, side)) = self.pixel_to_cell(event.position) else {
            return;
        };

        // Cmd+Click hyperlink activation (works in both normal and mouse-reporting TUI modes).
        if event.button == MouseButton::Left && event.modifiers.platform {
            self.update_hovered_hyperlink(event.position);
            if let Some(link) = self.hovered_link.clone() {
                self.activate_hyperlink(&link.target, window, cx);
                cx.stop_propagation();
                return;
            }
        }

        // Mouse reporting mode (agy TUI, vim, htop, tmux).
        if self.should_report_mouse(event.modifiers) {
            if let Some(code) = mouse_button_code(event.button) {
                self.mouse_button_down = Some(event.button);
                self.last_mouse_cell = Some((row, col));
                self.report_mouse_event(code, col, row, true, event.modifiers);
            }
            cx.notify();
            return;
        }

        // Local text selection on left click (Option+Drag triggers rectangular block selection).
        if event.button == MouseButton::Left {
            let point = self.viewport_to_grid_point(row, col);
            let sel_type = selection_type_for_mouse_down(event.modifiers, event.click_count);
            self.term.selection = Some(Selection::new(sel_type, point, side));
            self.selecting = true;
            self.block_selecting = matches!(sel_type, SelectionType::Block);
            cx.notify();
        }
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.last_mouse_pos = Some(event.position);
        self.cmd_held = event.modifiers.platform;
        self.alt_held = event.modifiers.alt;

        if self.cmd_held {
            let prev = self
                .hovered_link
                .as_ref()
                .map(|l| (l.viewport_row, l.start_col, l.end_col));
            self.update_hovered_hyperlink(event.position);
            let next = self
                .hovered_link
                .as_ref()
                .map(|l| (l.viewport_row, l.start_col, l.end_col));
            if prev != next {
                cx.notify();
            }
        } else if self.hovered_link.take().is_some() {
            cx.notify();
        }

        let Some((row, col, side)) = self.pixel_to_cell(event.position) else {
            return;
        };

        // Keep active local/block selection uninterrupted even if modifier key is released mid-drag.
        if self.selecting {
            if event.dragging() {
                // Auto-scroll when dragging slightly above/below viewport edges.
                let b = self.last_grid_bounds;
                if event.position.y < b.origin.y + px(PADDING_Y) {
                    self.term.scroll_display(Scroll::Delta(1));
                } else if event.position.y > b.origin.y + b.size.height - px(PADDING_Y) {
                    self.term.scroll_display(Scroll::Delta(-1));
                }
                let point = self.viewport_to_grid_point(row, col);
                if let Some(sel) = self.term.selection.as_mut() {
                    sel.update(point, side);
                }
            } else {
                self.selecting = false;
                self.block_selecting = false;
            }
            cx.notify();
            return;
        }

        // Mouse reporting motion/drag.
        if self.should_report_mouse(event.modifiers) {
            let mode = *self.term.mode();
            let is_drag = self.mouse_button_down.is_some();
            let wants_motion = (is_drag
                && mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION))
                || (!is_drag && mode.contains(TermMode::MOUSE_MOTION));
            if wants_motion && self.last_mouse_cell != Some((row, col)) {
                self.last_mouse_cell = Some((row, col));
                let base = self
                    .mouse_button_down
                    .and_then(mouse_button_code)
                    .unwrap_or(3);
                self.report_mouse_event(base + 32, col, row, true, event.modifiers);
            }
        }
    }

    fn handle_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cmd_held = event.modifiers.platform;
        self.alt_held = event.modifiers.alt;

        if let Some(down_btn) = self.mouse_button_down.take() {
            if self.term.mode().intersects(TermMode::MOUSE_MODE) {
                if let Some((row, col, _)) = self.pixel_to_cell(event.position) {
                    let code = if self.term.mode().contains(TermMode::SGR_MOUSE) {
                        mouse_button_code(down_btn).unwrap_or(0)
                    } else {
                        3 // X10 release code
                    };
                    self.report_mouse_event(code, col, row, false, event.modifiers);
                }
            }
            self.last_mouse_cell = None;
            return;
        }

        if self.selecting {
            self.selecting = false;
            self.block_selecting = false;
            if self
                .term
                .selection
                .as_ref()
                .map(|s| s.is_empty())
                .unwrap_or(false)
            {
                self.term.selection = None;
            }
            cx.notify();
        }
    }

    fn handle_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let lines_delta: i32 = match event.delta {
            ScrollDelta::Lines(delta) => {
                let raw = delta.y * 3.0;
                if raw.abs() < 1.0 && raw != 0.0 {
                    raw.signum() as i32
                } else {
                    raw.round() as i32
                }
            }
            ScrollDelta::Pixels(delta) => {
                self.scroll_pixel_accum += f32::from(delta.y);
                let step = self.metrics.cell_height.max(12.0);
                let whole = (self.scroll_pixel_accum / step).trunc() as i32;
                self.scroll_pixel_accum -= whole as f32 * step;
                whole
            }
        };

        if lines_delta == 0 {
            return;
        }

        let mode = *self.term.mode();

        // Mouse protocol wheel reporting.
        if self.should_report_mouse(event.modifiers) {
            if let Some((row, col, _)) = self.pixel_to_cell(event.position) {
                let button = if lines_delta > 0 { 64 } else { 65 };
                let count = lines_delta.unsigned_abs().min(10);
                for _ in 0..count {
                    self.report_mouse_event(button, col, row, true, event.modifiers);
                }
            }
            return;
        }

        // Alternate screen scrolling (less, man, git log) translates wheel to Up/Down arrows.
        if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            let seq: &[u8] = if lines_delta > 0 {
                if mode.contains(TermMode::APP_CURSOR) {
                    b"\x1bOA"
                } else {
                    b"\x1b[A"
                }
            } else if mode.contains(TermMode::APP_CURSOR) {
                b"\x1bOB"
            } else {
                b"\x1b[B"
            };
            let count = lines_delta.unsigned_abs().min(10);
            for _ in 0..count {
                let _ = self.write_bytes(seq);
            }
            return;
        }

        // Normal scrollback scrolling: positive delta scrolls UP into history.
        self.term.scroll_display(Scroll::Delta(lines_delta));
        if self.cmd_held {
            if let Some(pos) = self.last_mouse_pos {
                self.update_hovered_hyperlink(pos);
            }
        }
        cx.notify();
    }

    fn update_hovered_hyperlink(&mut self, pos: Point<Pixels>) {
        let Some((viewport_row, col, _)) = self.pixel_to_cell(pos) else {
            self.hovered_link = None;
            return;
        };
        let grid_line = Line(viewport_row as i32 - self.term.grid().display_offset() as i32);
        let grid = self.term.grid();
        let cols = self.term.columns();
        if col >= cols {
            self.hovered_link = None;
            return;
        }
        if grid_line < self.term.topmost_line() || grid_line > self.term.bottommost_line() {
            self.hovered_link = None;
            return;
        }

        let row = &grid[grid_line];

        // 1. Check native OSC 8 hyperlink attached to the cell.
        if let Some(link) = row[Column(col)].hyperlink() {
            if let Some(target) = parse_osc8_uri(link.uri()) {
                let mut start_col = col;
                while start_col > 0 {
                    let prev_same = row[Column(start_col - 1)]
                        .hyperlink()
                        .map(|l| l.id() == link.id() && l.uri() == link.uri())
                        .unwrap_or(false);
                    if prev_same {
                        start_col -= 1;
                    } else {
                        break;
                    }
                }
                let mut end_col = col;
                while end_col + 1 < cols {
                    let next_same = row[Column(end_col + 1)]
                        .hyperlink()
                        .map(|l| l.id() == link.id() && l.uri() == link.uri())
                        .unwrap_or(false);
                    if next_same {
                        end_col += 1;
                    } else {
                        break;
                    }
                }
                let tooltip = format_hyperlink_tooltip(&target, &self.host_id);
                self.hovered_link = Some(HoveredHyperlink {
                    viewport_row,
                    start_col,
                    end_col,
                    target,
                    tooltip,
                    anchor_pos: pos,
                });
                return;
            }
        }

        // 2. Regex detection across the visual row text with byte-to-column mapping.
        let (line_text, byte_to_col) = extract_row_text_with_col_map(row, cols);
        for m in detect_hyperlinks(&line_text) {
            let Some(&start_col) = byte_to_col.get(m.start_byte) else {
                continue;
            };
            let end_byte = m.end_byte.saturating_sub(1);
            let Some(&end_col) = byte_to_col.get(end_byte) else {
                continue;
            };
            // Expand end_col across trailing wide spacer if needed.
            let end_col = if end_col + 1 < cols
                && row[Column(end_col)].flags.contains(CellFlags::WIDE_CHAR)
            {
                end_col + 1
            } else {
                end_col
            };
            if col >= start_col && col <= end_col {
                let tooltip = format_hyperlink_tooltip(&m.target, &self.host_id);
                self.hovered_link = Some(HoveredHyperlink {
                    viewport_row,
                    start_col,
                    end_col,
                    target: m.target,
                    tooltip,
                    anchor_pos: pos,
                });
                return;
            }
        }

        self.hovered_link = None;
    }

    fn activate_hyperlink(&self, target: &HyperlinkTarget, window: &mut Window, cx: &mut App) {
        match target {
            HyperlinkTarget::WebUrl(url) => {
                if let Some(cb) = &self.on_open_url {
                    cb(url.clone(), window, cx);
                }
            }
            HyperlinkTarget::File {
                path,
                line_start,
                line_end,
                col,
            } => {
                let resolved = resolve_file_path(
                    path,
                    self.cwd_hint.as_deref(),
                    self.home_dir_hint.as_deref(),
                );
                if let Some(cb) = &self.on_open_file {
                    cb(
                        OpenFileRequest::with_lines(resolved, *line_start, *line_end, *col),
                        window,
                        cx,
                    );
                }
            }
        }
    }

    fn recompute_search_matches(&mut self) {
        self.search_matches.clear();
        if self.search_query.is_empty() {
            self.search_active_index = 0;
            return;
        }

        let needle = if self.search_case_sensitive {
            self.search_query.clone()
        } else {
            self.search_query.to_lowercase()
        };
        if needle.is_empty() {
            self.search_active_index = 0;
            return;
        }

        let top = self.term.topmost_line().0;
        let bottom = self.term.bottommost_line().0;
        let cols = self.term.columns();
        let grid = self.term.grid();

        for line_idx in top..=bottom {
            let line = Line(line_idx);
            let row = &grid[line];
            let (raw_text, byte_to_col) = extract_row_text_with_col_map(row, cols);
            if raw_text.trim().is_empty() {
                continue;
            }
            if self.search_case_sensitive {
                let mut offset = 0;
                while let Some(pos) = raw_text[offset..].find(&needle) {
                    let abs_start = offset + pos;
                    let abs_end = abs_start + needle.len();
                    if let (Some(&sc), Some(&ec)) = (
                        byte_to_col.get(abs_start),
                        byte_to_col.get(abs_end.saturating_sub(1)),
                    ) {
                        self.search_matches.push(SearchMatch {
                            line,
                            start_col: sc,
                            end_col: ec,
                        });
                    }
                    offset = abs_start + needle.chars().next().map(char::len_utf8).unwrap_or(1);
                }
            } else {
                // Case-insensitive search while preserving exact character-to-column positions.
                let chars: Vec<(usize, char)> = raw_text
                    .char_indices()
                    .map(|(b, ch)| (byte_to_col.get(b).copied().unwrap_or(0), ch))
                    .collect();
                let mut lower_str = String::with_capacity(raw_text.len());
                let mut lower_byte_to_col: Vec<usize> = Vec::with_capacity(raw_text.len());
                for (c_col, ch) in chars {
                    for lc in ch.to_lowercase() {
                        let mut buf = [0u8; 4];
                        let s = lc.encode_utf8(&mut buf);
                        lower_str.push_str(s);
                        for _ in 0..s.len() {
                            lower_byte_to_col.push(c_col);
                        }
                    }
                }
                let mut offset = 0;
                while let Some(pos) = lower_str[offset..].find(&needle) {
                    let abs_start = offset + pos;
                    let abs_end = abs_start + needle.len();
                    if let (Some(&sc), Some(&ec)) = (
                        lower_byte_to_col.get(abs_start),
                        lower_byte_to_col.get(abs_end.saturating_sub(1)),
                    ) {
                        self.search_matches.push(SearchMatch {
                            line,
                            start_col: sc,
                            end_col: ec,
                        });
                    }
                    offset = abs_start + needle.chars().next().map(char::len_utf8).unwrap_or(1);
                }
            }
        }

        if self.search_matches.is_empty() {
            self.search_active_index = 0;
        } else if self.search_active_index >= self.search_matches.len() {
            self.search_active_index = self.search_matches.len() - 1;
        }
    }

    fn jump_to_active_search_match(&mut self) {
        if let Some(m) = self.search_matches.get(self.search_active_index).cloned() {
            self.term
                .scroll_to_point(TermPoint::new(m.line, Column(m.start_col)));
        }
    }

    fn next_search_match(&mut self, cx: &mut Context<Self>) {
        if self.search_matches.is_empty() {
            return;
        }
        self.search_active_index = (self.search_active_index + 1) % self.search_matches.len();
        self.jump_to_active_search_match();
        cx.notify();
    }

    fn prev_search_match(&mut self, cx: &mut Context<Self>) {
        if self.search_matches.is_empty() {
            return;
        }
        if self.search_active_index == 0 {
            self.search_active_index = self.search_matches.len() - 1;
        } else {
            self.search_active_index -= 1;
        }
        self.jump_to_active_search_match();
        cx.notify();
    }

    fn toggle_search_case(&mut self, cx: &mut Context<Self>) {
        self.search_case_sensitive = !self.search_case_sensitive;
        self.recompute_search_matches();
        self.jump_to_active_search_match();
        cx.notify();
    }

    fn render_search_overlay(&self, cx: &mut Context<Self>) -> AnyElement {
        let count_text = if self.search_query.is_empty() {
            String::new()
        } else if self.search_matches.is_empty() {
            "0 / 0".to_string()
        } else {
            format!(
                "{} / {}",
                self.search_active_index + 1,
                self.search_matches.len()
            )
        };

        let query_display = if self.search_query.is_empty() {
            "搜索终端历史...".to_string()
        } else {
            self.search_query.clone()
        };
        let is_placeholder = self.search_query.is_empty();

        div()
            .id("terminal-search-overlay")
            .absolute()
            .top(px(8.0))
            .right(px(12.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(6.0))
            .bg(self.palette.surface_bg)
            .border_1()
            .border_color(if self.search_focused {
                self.palette.accent
            } else {
                self.palette.border
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseDownEvent, window, cx| {
                    this.search_focused = true;
                    window.focus(&this.focus_handle);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .w(px(190.0))
                    .h(px(22.0))
                    .px(px(6.0))
                    .rounded(px(4.0))
                    .bg(self.palette.window_bg)
                    .border_1()
                    .border_color(self.palette.border_subtle)
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .text_xs()
                    .text_color(if is_placeholder {
                        self.palette.text_muted
                    } else {
                        self.palette.text_primary
                    })
                    .child(query_display)
                    .when(self.search_focused, |el| {
                        el.child(
                            div()
                                .w(px(1.5))
                                .h(px(13.0))
                                .ml(px(1.0))
                                .bg(self.palette.accent),
                        )
                    }),
            )
            .child(
                div()
                    .min_w(px(42.0))
                    .text_xs()
                    .text_color(self.palette.text_secondary)
                    .child(count_text),
            )
            .child(
                div()
                    .id("terminal-search-case")
                    .px(px(5.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .text_xs()
                    .bg(if self.search_case_sensitive {
                        self.palette.accent_soft_bg
                    } else {
                        self.palette.surface_bg
                    })
                    .text_color(if self.search_case_sensitive {
                        self.palette.accent
                    } else {
                        self.palette.text_secondary
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _window, cx| {
                            this.toggle_search_case(cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child("Aa"),
            )
            .child(
                div()
                    .id("terminal-search-prev")
                    .px(px(5.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(self.palette.surface_hover_bg))
                    .text_xs()
                    .text_color(self.palette.text_secondary)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _window, cx| {
                            this.prev_search_match(cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child("↑"),
            )
            .child(
                div()
                    .id("terminal-search-next")
                    .px(px(5.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(self.palette.surface_hover_bg))
                    .text_xs()
                    .text_color(self.palette.text_secondary)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _window, cx| {
                            this.next_search_match(cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child("↓"),
            )
            .child(
                div()
                    .id("terminal-search-close")
                    .px(px(5.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(self.palette.surface_hover_bg))
                    .text_xs()
                    .text_color(self.palette.text_secondary)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, window, cx| {
                            this.close_search(cx);
                            window.focus(&this.focus_handle);
                            cx.stop_propagation();
                        }),
                    )
                    .child("×"),
            )
            .into_any_element()
    }

    fn render_hyperlink_tooltip(&self, link: &HoveredHyperlink) -> AnyElement {
        let local_x = (f32::from(link.anchor_pos.x - self.last_grid_bounds.origin.x) + 6.0)
            .clamp(8.0, (f32::from(self.last_grid_bounds.size.width) - 240.0).max(8.0));
        let local_y = (f32::from(link.anchor_pos.y - self.last_grid_bounds.origin.y) - 28.0)
            .max(8.0);

        div()
            .absolute()
            .left(px(local_x))
            .top(px(local_y))
            .px(px(8.0))
            .py(px(3.0))
            .rounded(px(4.0))
            .bg(self.palette.surface_bg)
            .border_1()
            .border_color(self.palette.border)
            .text_xs()
            .text_color(self.palette.text_primary)
            .child(link.tooltip.clone())
            .into_any_element()
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let source = if self.search_open && self.search_focused {
            &self.search_query
        } else {
            &self.ime_marked_text
        };
        let total_u16 = utf16_len(source);
        let start = range_utf16.start.min(total_u16);
        let end = range_utf16.end.min(total_u16).max(start);
        *adjusted_range = Some(start..end);
        let byte_start = utf16_offset_to_byte(source, start);
        let byte_end = utf16_offset_to_byte(source, end);
        Some(source[byte_start..byte_end].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        if self.search_open && self.search_focused {
            let end = utf16_len(&self.search_query);
            return Some(UTF16Selection {
                range: end..end,
                reversed: false,
            });
        }
        let range = self.ime_marked_selected_range.clone().unwrap_or_else(|| {
            let len = utf16_len(&self.ime_marked_text);
            len..len
        });
        Some(UTF16Selection {
            range,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        if self.search_open && self.search_focused {
            return self.search_marked_range.clone();
        }
        if self.ime_marked_text.is_empty() {
            None
        } else {
            Some(0..utf16_len(&self.ime_marked_text))
        }
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.search_open && self.search_focused {
            self.search_marked_range = None;
            cx.notify();
            return;
        }
        if !self.ime_marked_text.is_empty() {
            self.ime_marked_text.clear();
            self.ime_marked_selected_range = None;
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.search_open && self.search_focused {
            let replace_range = range_utf16
                .or_else(|| self.search_marked_range.take())
                .unwrap_or_else(|| {
                    let end = utf16_len(&self.search_query);
                    end..end
                });
            let total_u16 = utf16_len(&self.search_query);
            let s = replace_range.start.min(total_u16);
            let e = replace_range.end.min(total_u16).max(s);
            let bs = utf16_offset_to_byte(&self.search_query, s);
            let be = utf16_offset_to_byte(&self.search_query, e);
            self.search_query.replace_range(bs..be, text);
            self.search_marked_range = None;
            self.recompute_search_matches();
            self.jump_to_active_search_match();
            cx.notify();
            return;
        }

        // Terminal commit: clear preedit and forward composed UTF-8 text to PTY.
        self.ime_marked_text.clear();
        self.ime_marked_selected_range = None;
        if !text.is_empty() {
            self.send_input_bytes(text.as_bytes(), cx);
        } else {
            cx.notify();
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.search_open && self.search_focused {
            let replace_range = range_utf16
                .or_else(|| self.search_marked_range.clone())
                .unwrap_or_else(|| {
                    let end = utf16_len(&self.search_query);
                    end..end
                });
            let total_u16 = utf16_len(&self.search_query);
            let s = replace_range.start.min(total_u16);
            let e = replace_range.end.min(total_u16).max(s);
            let bs = utf16_offset_to_byte(&self.search_query, s);
            let be = utf16_offset_to_byte(&self.search_query, e);
            self.search_query.replace_range(bs..be, new_text);
            let inserted_u16 = utf16_len(new_text);
            self.search_marked_range = if new_text.is_empty() {
                None
            } else {
                Some(s..(s + inserted_u16))
            };
            self.recompute_search_matches();
            cx.notify();
            return;
        }

        // Terminal IME composition update: display live preedit at the cursor.
        if let Some(r) = range_utf16 {
            let total = utf16_len(&self.ime_marked_text);
            let s = r.start.min(total);
            let e = r.end.min(total).max(s);
            let bs = utf16_offset_to_byte(&self.ime_marked_text, s);
            let be = utf16_offset_to_byte(&self.ime_marked_text, e);
            self.ime_marked_text.replace_range(bs..be, new_text);
        } else {
            self.ime_marked_text = new_text.to_string();
        }

        if self.ime_marked_text.is_empty() {
            self.ime_marked_selected_range = None;
        } else {
            let total = utf16_len(&self.ime_marked_text);
            self.ime_marked_selected_range = Some(new_selected_range.unwrap_or(total..total));
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Position macOS IME candidate window directly under the search input or terminal cursor.
        if self.search_open && self.search_focused {
            let x = element_bounds.origin.x + element_bounds.size.width - px(290.0);
            let y = element_bounds.origin.y + px(14.0);
            return Some(Bounds::new(point(x, y), size(px(120.0), px(22.0))));
        }

        let cursor_point = self.term.renderable_content().cursor.point;
        let display_offset = self.term.grid().display_offset() as i32;
        let viewport_row = (cursor_point.line.0 + display_offset)
            .clamp(0, self.term.screen_lines().saturating_sub(1) as i32)
            as f32;
        let col = cursor_point.column.0 as f32;

        let x = element_bounds.origin.x + px(PADDING_X + col * self.metrics.cell_width);
        let y = element_bounds.origin.y + px(PADDING_Y + viewport_row * self.metrics.cell_height);
        Some(Bounds::new(
            point(x, y),
            size(px(self.metrics.cell_width), px(self.metrics.cell_height)),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_focused = self.focus_handle.is_focused(window);
        self.sync_focus_state(is_focused);

        let entity = cx.entity().clone();
        let search_open = self.search_open;
        let hovered_link = self.hovered_link.clone();

        let mut root = div()
            .id(("terminal-view", self.id.0))
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(self.palette.terminal_bg)
            .on_action(cx.listener(|this, _: &ClearTerminal, _window, cx| {
                this.clear_screen(cx);
            }))
            .on_action(cx.listener(|this, _: &TerminalTab, _window, cx| {
                if !(this.search_open && this.search_focused) {
                    this.send_input_bytes(b"\t", cx);
                }
            }))
            .on_action(cx.listener(|this, _: &TerminalTabPrev, _window, cx| {
                if !(this.search_open && this.search_focused) {
                    this.send_input_bytes(b"\x1b[Z", cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FindInActiveView, window, cx| {
                if this.search_open && this.search_focused {
                    this.close_search(cx);
                    window.focus(&this.focus_handle);
                } else {
                    this.open_search(cx);
                    window.focus(&this.focus_handle);
                }
            }))
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_modifiers_changed(cx.listener(Self::handle_modifiers_changed))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::handle_mouse_down))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::handle_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::handle_mouse_up))
            .on_scroll_wheel(cx.listener(Self::handle_scroll_wheel))
            .child(TerminalGridElement { view: entity });

        if search_open {
            root = root.child(self.render_search_overlay(cx));
        }

        if let Some(link) = hovered_link {
            root = root.child(self.render_hyperlink_tooltip(&link));
        }

        root
    }
}

// ============================================================================
// Custom Metal GPUI Element for High-Performance Terminal Grid Rendering
// ============================================================================

struct TerminalGridElement {
    view: Entity<TerminalView>,
}

struct TerminalGridPrepaint {
    hitbox: Hitbox,
    cursor_style: CursorStyle,
}

impl IntoElement for TerminalGridElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TerminalGridElement {
    type RequestLayoutState = ();
    type PrepaintState = TerminalGridPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.0).into();
        style.size.height = gpui::relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let cursor_style = self.view.update(cx, |view, _cx| {
            view.sync_layout_and_resize(bounds, window);
            if view.hovered_link.is_some() {
                CursorStyle::PointingHand
            } else if view.block_selecting || view.alt_held {
                CursorStyle::Crosshair
            } else if view.term.mode().intersects(TermMode::MOUSE_MODE) && !view.cmd_held {
                CursorStyle::Arrow
            } else {
                CursorStyle::IBeam
            }
        });
        TerminalGridPrepaint {
            hitbox,
            cursor_style,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.set_cursor_style(prepaint.cursor_style, &prepaint.hitbox);

        let focus_handle = self.view.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.view.clone()),
            cx,
        );

        paint_terminal_grid(&self.view, bounds, window, cx);
    }
}

#[derive(Clone)]
struct SnapshotCell {
    c: char,
    zerowidth: Option<Vec<char>>,
    fg: Hsla,
    bg: Hsla,
    flags: CellFlags,
    underline_color: Option<Hsla>,
    selected: bool,
    search_hit: u8, // 0 = none, 1 = match, 2 = active match
    link_hover: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RunStyleKey {
    fg: u32,
    bold: bool,
    italic: bool,
    underline: bool,
    wavy: bool,
    strikethrough: bool,
    underline_color: u32,
}

fn hsla_bits(c: Hsla) -> u32 {
    let r = c.to_rgb();
    let rb = (r.r.clamp(0.0, 1.0) * 255.0) as u32;
    let gb = (r.g.clamp(0.0, 1.0) * 255.0) as u32;
    let bb = (r.b.clamp(0.0, 1.0) * 255.0) as u32;
    let ab = (r.a.clamp(0.0, 1.0) * 255.0) as u32;
    (rb << 24) | (gb << 16) | (bb << 8) | ab
}

fn paint_terminal_grid(
    view_entity: &Entity<TerminalView>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    // Snapshot visible terminal data quickly while holding read borrow, then release borrow
    // during GPUI paint calls.
    let (
        palette,
        metrics,
        font_family,
        ligatures,
        rows_count,
        cols_count,
        cells,
        cursor_info,
        is_focused,
        display_offset,
        history_size,
        ime_marked_text,
        search_focused,
    ) = {
        let view = view_entity.read(cx);
        let palette = view.palette;
        let metrics = view.metrics;
        let font_family = view
            .resolved_font_family
            .clone()
            .unwrap_or_else(|| SharedString::from("Menlo"));
        let ligatures = view.config.ligatures;
        let rows_count = view.term.screen_lines();
        let cols_count = view.term.columns();
        let history_size = view.term.history_size();
        let is_focused = view.focus_handle.is_focused(window) && !view.search_focused;
        let ime_marked_text = view.ime_marked_text.clone();
        let search_focused = view.search_open && view.search_focused;

        let content = view.term.renderable_content();
        let display_offset = content.display_offset;
        let selection = content.selection;
        let term_colors = content.colors;
        let cursor = content.cursor;

        let default_cell = SnapshotCell {
            c: ' ',
            zerowidth: None,
            fg: palette.terminal_fg,
            bg: palette.terminal_bg,
            flags: CellFlags::empty(),
            underline_color: None,
            selected: false,
            search_hit: 0,
            link_hover: false,
        };
        let mut grid_cells = vec![default_cell; rows_count * cols_count];

        for indexed in content.display_iter {
            let vp_line = indexed.point.line.0 + display_offset as i32;
            if vp_line < 0 || (vp_line as usize) >= rows_count {
                continue;
            }
            let r = vp_line as usize;
            let c = indexed.point.column.0;
            if c >= cols_count {
                continue;
            }

            let cell = indexed.cell;
            let (fg, bg) = resolve_cell_colors(cell, term_colors, &palette);
            let underline_color = cell
                .underline_color()
                .map(|uc| resolve_ansi_color(uc, term_colors, &palette));
            let selected = selection
                .map(|sel| sel.contains_cell(&indexed, cursor.point, cursor.shape))
                .unwrap_or(false);
            let link_hover = view
                .hovered_link
                .as_ref()
                .map(|l| l.viewport_row == r && c >= l.start_col && c <= l.end_col)
                .unwrap_or(false);

            grid_cells[r * cols_count + c] = SnapshotCell {
                c: cell.c,
                zerowidth: cell.zerowidth().map(|zw| zw.to_vec()),
                fg: if link_hover { palette.accent } else { fg },
                bg,
                flags: cell.flags,
                underline_color,
                selected,
                search_hit: 0,
                link_hover,
            };
        }

        // Apply search match highlights to visible rows.
        if view.search_open && !view.search_matches.is_empty() {
            for (idx, m) in view.search_matches.iter().enumerate() {
                let vp_line = m.line.0 + display_offset as i32;
                if vp_line < 0 || (vp_line as usize) >= rows_count {
                    continue;
                }
                let r = vp_line as usize;
                let hit_level = if idx == view.search_active_index { 2 } else { 1 };
                for c in m.start_col..=m.end_col.min(cols_count.saturating_sub(1)) {
                    let slot = &mut grid_cells[r * cols_count + c];
                    if hit_level > slot.search_hit {
                        slot.search_hit = hit_level;
                    }
                }
            }
        }

        let cursor_vp_row = cursor.point.line.0 + display_offset as i32;
        let cursor_info = if cursor.shape != CursorShape::Hidden
            && cursor_vp_row >= 0
            && (cursor_vp_row as usize) < rows_count
            && cursor.point.column.0 < cols_count
        {
            Some((cursor_vp_row as usize, cursor.point.column.0, cursor.shape))
        } else {
            None
        };

        (
            palette,
            metrics,
            font_family,
            ligatures,
            rows_count,
            cols_count,
            grid_cells,
            cursor_info,
            is_focused,
            display_offset,
            history_size,
            ime_marked_text,
            search_focused,
        )
    };

    // Paint base terminal background.
    window.paint_quad(fill(bounds, palette.terminal_bg));

    let origin_x = f32::from(bounds.origin.x) + PADDING_X;
    let origin_y = f32::from(bounds.origin.y) + PADDING_Y;
    let cw = metrics.cell_width;
    let ch = metrics.cell_height;
    let font_size = px(metrics.font_size);
    let line_height = px(ch);
    let features = if ligatures {
        FontFeatures::default()
    } else {
        FontFeatures::disable_ligatures()
    };

    let search_match_bg: Hsla = if palette.is_dark {
        rgba(0xd2992248).into()
    } else {
        rgba(0xd2992238).into()
    };
    let search_active_bg: Hsla = if palette.is_dark {
        rgba(0xf0b42999).into()
    } else {
        rgba(0xe3a00880).into()
    };

    // Pass 1: Backgrounds, search highlights, and selection highlights (coalesced per row).
    for r in 0..rows_count {
        let row_y = origin_y + r as f32 * ch;
        let row_slice = &cells[r * cols_count..(r + 1) * cols_count];

        let mut c = 0;
        while c < cols_count {
            let cell = &row_slice[c];
            let effective_bg = if cell.selected {
                Some(palette.terminal_selection)
            } else if cell.search_hit == 2 {
                Some(search_active_bg)
            } else if cell.search_hit == 1 {
                Some(search_match_bg)
            } else if hsla_bits(cell.bg) != hsla_bits(palette.terminal_bg) {
                Some(cell.bg)
            } else {
                None
            };

            if let Some(bg_color) = effective_bg {
                let start_c = c;
                let bg_key = hsla_bits(bg_color);
                c += 1;
                while c < cols_count {
                    let nc = &row_slice[c];
                    let next_bg = if nc.selected {
                        Some(palette.terminal_selection)
                    } else if nc.search_hit == 2 {
                        Some(search_active_bg)
                    } else if nc.search_hit == 1 {
                        Some(search_match_bg)
                    } else if hsla_bits(nc.bg) != hsla_bits(palette.terminal_bg) {
                        Some(nc.bg)
                    } else {
                        None
                    };
                    if next_bg.map(hsla_bits) == Some(bg_key) {
                        c += 1;
                    } else {
                        break;
                    }
                }
                let rect = Bounds::new(
                    point(px(origin_x + start_c as f32 * cw), px(row_y)),
                    size(px((c - start_c) as f32 * cw), px(ch)),
                );
                window.paint_quad(fill(rect, bg_color));
            } else {
                c += 1;
            }
        }
    }

    // Pass 2: Text glyph runs (ASCII single-width runs coalesced for ligatures; CJK/Emoji/wide
    // glyphs anchored precisely to their cell column so grid alignment never drifts).
    let text_system = window.text_system().clone();
    for r in 0..rows_count {
        let row_y = origin_y + r as f32 * ch;
        let row_slice = &cells[r * cols_count..(r + 1) * cols_count];

        let mut c = 0;
        while c < cols_count {
            let cell = &row_slice[c];
            if cell
                .flags
                .intersects(CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER)
            {
                c += 1;
                continue;
            }

            let has_decoration = cell.flags.intersects(CellFlags::ALL_UNDERLINES)
                || cell.flags.contains(CellFlags::STRIKEOUT)
                || cell.link_hover;
            if cell.c == ' ' && cell.zerowidth.is_none() && !has_decoration {
                c += 1;
                continue;
            }

            let is_fast_ascii = cell.c.is_ascii()
                && !cell.c.is_ascii_control()
                && cell.zerowidth.is_none()
                && !cell.flags.contains(CellFlags::WIDE_CHAR);

            if is_fast_ascii {
                let start_c = c;
                let style_key = make_run_style_key(cell);
                let mut run_text = String::with_capacity(32);
                run_text.push(cell.c);
                c += 1;

                while c < cols_count {
                    let nc = &row_slice[c];
                    if nc.flags.intersects(
                        CellFlags::WIDE_CHAR
                            | CellFlags::WIDE_CHAR_SPACER
                            | CellFlags::LEADING_WIDE_CHAR_SPACER,
                    ) || nc.zerowidth.is_some()
                        || !nc.c.is_ascii()
                        || nc.c.is_ascii_control()
                    {
                        break;
                    }
                    if make_run_style_key(nc) != style_key {
                        break;
                    }
                    // Break long trailing spaces so we don't shape empty trailing runs.
                    if nc.c == ' '
                        && !nc.flags.intersects(CellFlags::ALL_UNDERLINES)
                        && !nc.flags.contains(CellFlags::STRIKEOUT)
                        && !nc.link_hover
                    {
                        let next_is_space = row_slice
                            .get(c + 1)
                            .map(|x| x.c == ' ' && !x.link_hover)
                            .unwrap_or(true);
                        if next_is_space {
                            break;
                        }
                    }
                    run_text.push(nc.c);
                    c += 1;
                }

                let run = build_text_run(cell, run_text.len(), &font_family, &features);
                let shaped = text_system.shape_line(
                    SharedString::from(run_text),
                    font_size,
                    &[run],
                    None,
                );
                let _ = shaped.paint(
                    point(px(origin_x + start_c as f32 * cw), px(row_y)),
                    line_height,
                    window,
                    cx,
                );
            } else {
                // Wide CJK / Emoji / non-ASCII / combining sequence: anchor exactly at column `c`.
                let mut glyph_str = String::with_capacity(8);
                glyph_str.push(cell.c);
                if let Some(zw) = &cell.zerowidth {
                    for &ch_zw in zw {
                        glyph_str.push(ch_zw);
                    }
                }
                let run = build_text_run(cell, glyph_str.len(), &font_family, &features);
                let shaped = text_system.shape_line(
                    SharedString::from(glyph_str),
                    font_size,
                    &[run],
                    None,
                );
                let _ = shaped.paint(
                    point(px(origin_x + c as f32 * cw), px(row_y)),
                    line_height,
                    window,
                    cx,
                );
                c += if cell.flags.contains(CellFlags::WIDE_CHAR) {
                    2
                } else {
                    1
                };
            }
        }
    }

    // Pass 3: Cursor rendering (Block / Beam / Underline / HollowBlock, focused vs unfocused).
    if let Some((cur_row, cur_col, shape)) = cursor_info {
        let cur_cell = &cells[cur_row * cols_count + cur_col];
        let cur_width = if cur_cell.flags.contains(CellFlags::WIDE_CHAR) {
            cw * 2.0
        } else {
            cw
        };
        let cur_x = origin_x + cur_col as f32 * cw;
        let cur_y = origin_y + cur_row as f32 * ch;
        let cur_rect = Bounds::new(point(px(cur_x), px(cur_y)), size(px(cur_width), px(ch)));

        if !is_focused {
            window.paint_quad(outline(
                cur_rect,
                palette.terminal_cursor,
                BorderStyle::Solid,
            ));
        } else {
            match shape {
                CursorShape::Block => {
                    window.paint_quad(fill(cur_rect, palette.terminal_cursor));
                    // Repaint character under block cursor in contrasting background color.
                    if cur_cell.c != ' '
                        && !cur_cell
                            .flags
                            .intersects(CellFlags::WIDE_CHAR_SPACER | CellFlags::HIDDEN)
                    {
                        let mut glyph_str = String::with_capacity(4);
                        glyph_str.push(cur_cell.c);
                        if let Some(zw) = &cur_cell.zerowidth {
                            for &z in zw {
                                glyph_str.push(z);
                            }
                        }
                        let run = TextRun {
                            len: glyph_str.len(),
                            font: Font {
                                family: font_family.clone(),
                                features: features.clone(),
                                fallbacks: None,
                                weight: if cur_cell.flags.contains(CellFlags::BOLD) {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::NORMAL
                                },
                                style: if cur_cell.flags.contains(CellFlags::ITALIC) {
                                    FontStyle::Italic
                                } else {
                                    FontStyle::Normal
                                },
                            },
                            color: palette.terminal_bg,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let shaped = text_system.shape_line(
                            SharedString::from(glyph_str),
                            font_size,
                            &[run],
                            None,
                        );
                        let _ =
                            shaped.paint(point(px(cur_x), px(cur_y)), line_height, window, cx);
                    }
                }
                CursorShape::Beam => {
                    let beam = Bounds::new(point(px(cur_x), px(cur_y)), size(px(2.0), px(ch)));
                    window.paint_quad(fill(beam, palette.terminal_cursor));
                }
                CursorShape::Underline => {
                    let ul = Bounds::new(
                        point(px(cur_x), px(cur_y + ch - 2.0)),
                        size(px(cur_width), px(2.0)),
                    );
                    window.paint_quad(fill(ul, palette.terminal_cursor));
                }
                CursorShape::HollowBlock => {
                    window.paint_quad(outline(
                        cur_rect,
                        palette.terminal_cursor,
                        BorderStyle::Solid,
                    ));
                }
                CursorShape::Hidden => {}
            }
        }

        // Pass 4: Live CJK IME preedit/marked-text overlay right at the terminal cursor.
        if !ime_marked_text.is_empty() && !search_focused {
            let run = TextRun {
                len: ime_marked_text.len(),
                font: Font {
                    family: font_family.clone(),
                    features: features.clone(),
                    fallbacks: None,
                    weight: FontWeight::NORMAL,
                    style: FontStyle::Normal,
                },
                color: palette.terminal_fg,
                background_color: None,
                underline: Some(UnderlineStyle {
                    thickness: px(1.5),
                    color: Some(palette.accent),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let shaped = text_system.shape_line(
                SharedString::from(ime_marked_text.clone()),
                font_size,
                &[run],
                None,
            );
            let preedit_w = f32::from(shaped.width).max(cw) + 6.0;
            let max_x = f32::from(bounds.origin.x + bounds.size.width) - preedit_w - 4.0;
            let draw_x = cur_x.min(max_x.max(origin_x));
            let preedit_bounds = Bounds::new(
                point(px(draw_x - 2.0), px(cur_y)),
                size(px(preedit_w), px(ch)),
            );
            window.paint_quad(quad(
                preedit_bounds,
                px(3.0),
                palette.surface_bg,
                px(1.0),
                palette.accent,
                BorderStyle::Solid,
            ));
            let _ = shaped.paint(point(px(draw_x + 1.0), px(cur_y)), line_height, window, cx);
        }
    }

    // Pass 5: Subtle scrollback indicator bar when viewing scrollback history.
    if history_size > 0 && display_offset > 0 {
        let total_lines = (history_size + rows_count) as f32;
        let track_h = (f32::from(bounds.size.height) - 12.0).max(20.0);
        let thumb_h = ((rows_count as f32 / total_lines) * track_h).clamp(24.0, track_h);
        let scroll_ratio = 1.0 - (display_offset as f32 / history_size as f32).clamp(0.0, 1.0);
        let thumb_y = f32::from(bounds.origin.y) + 6.0 + scroll_ratio * (track_h - thumb_h);
        let thumb_x = f32::from(bounds.origin.x + bounds.size.width) - 7.0;
        let thumb_color: Hsla = if palette.is_dark {
            rgba(0x9da7b566).into()
        } else {
            rgba(0x57606a55).into()
        };
        window.paint_quad(quad(
            Bounds::new(point(px(thumb_x), px(thumb_y)), size(px(4.0), px(thumb_h))),
            px(2.0),
            thumb_color,
            px(0.0),
            gpui::transparent_black(),
            BorderStyle::Solid,
        ));
    }
}

fn make_run_style_key(cell: &SnapshotCell) -> RunStyleKey {
    let underline = cell.flags.intersects(CellFlags::ALL_UNDERLINES) || cell.link_hover;
    let wavy = cell.flags.contains(CellFlags::UNDERCURL);
    let ul_col = if cell.link_hover {
        cell.fg
    } else {
        cell.underline_color.unwrap_or(cell.fg)
    };
    RunStyleKey {
        fg: hsla_bits(cell.fg),
        bold: cell.flags.contains(CellFlags::BOLD),
        italic: cell.flags.contains(CellFlags::ITALIC),
        underline,
        wavy,
        strikethrough: cell.flags.contains(CellFlags::STRIKEOUT),
        underline_color: if underline { hsla_bits(ul_col) } else { 0 },
    }
}

fn build_text_run(
    cell: &SnapshotCell,
    byte_len: usize,
    font_family: &SharedString,
    features: &FontFeatures,
) -> TextRun {
    let underline = if cell.link_hover {
        Some(UnderlineStyle {
            thickness: px(1.0),
            color: Some(cell.fg),
            wavy: false,
        })
    } else if cell.flags.intersects(CellFlags::ALL_UNDERLINES) {
        Some(UnderlineStyle {
            thickness: px(if cell.flags.contains(CellFlags::DOUBLE_UNDERLINE) {
                2.0
            } else {
                1.0
            }),
            color: Some(cell.underline_color.unwrap_or(cell.fg)),
            wavy: cell.flags.contains(CellFlags::UNDERCURL),
        })
    } else {
        None
    };

    let strikethrough = if cell.flags.contains(CellFlags::STRIKEOUT) {
        Some(StrikethroughStyle {
            thickness: px(1.0),
            color: Some(cell.fg),
        })
    } else {
        None
    };

    TextRun {
        len: byte_len,
        font: Font {
            family: font_family.clone(),
            features: features.clone(),
            fallbacks: None,
            weight: if cell.flags.contains(CellFlags::BOLD) {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            },
            style: if cell.flags.contains(CellFlags::ITALIC) {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
        },
        color: cell.fg,
        background_color: None,
        underline,
        strikethrough,
    }
}

// ============================================================================
// Color Resolution (24-bit Truecolor, 256-color, 16 ANSI, DIM/INVERSE/HIDDEN)
// ============================================================================

fn resolve_cell_colors(
    cell: &Cell,
    term_colors: &alacritty_terminal::term::color::Colors,
    palette: &ThemePalette,
) -> (Hsla, Hsla) {
    let mut fg = resolve_ansi_color(cell.fg, term_colors, palette);
    let mut bg = resolve_ansi_color(cell.bg, term_colors, palette);

    if cell.flags.contains(CellFlags::DIM) {
        fg = blend_hsla(fg, bg, 0.35);
    }

    if cell.flags.contains(CellFlags::INVERSE) {
        std::mem::swap(&mut fg, &mut bg);
    }

    if cell.flags.contains(CellFlags::HIDDEN) {
        fg = bg;
    }

    (fg, bg)
}

fn resolve_ansi_color(
    color: AnsiColor,
    term_colors: &alacritty_terminal::term::color::Colors,
    palette: &ThemePalette,
) -> Hsla {
    match color {
        AnsiColor::Spec(rgb_val) => vte_rgb_to_hsla(rgb_val),
        AnsiColor::Indexed(idx) => {
            if let Some(overridden) = term_colors[idx as usize] {
                return vte_rgb_to_hsla(overridden);
            }
            xterm_256_color(idx, palette)
        }
        AnsiColor::Named(named) => {
            if let Some(overridden) = term_colors[named] {
                return vte_rgb_to_hsla(overridden);
            }
            match named {
                NamedColor::Black => palette.ansi[0],
                NamedColor::Red => palette.ansi[1],
                NamedColor::Green => palette.ansi[2],
                NamedColor::Yellow => palette.ansi[3],
                NamedColor::Blue => palette.ansi[4],
                NamedColor::Magenta => palette.ansi[5],
                NamedColor::Cyan => palette.ansi[6],
                NamedColor::White => palette.ansi[7],
                NamedColor::BrightBlack => palette.ansi[8],
                NamedColor::BrightRed => palette.ansi[9],
                NamedColor::BrightGreen => palette.ansi[10],
                NamedColor::BrightYellow => palette.ansi[11],
                NamedColor::BrightBlue => palette.ansi[12],
                NamedColor::BrightMagenta => palette.ansi[13],
                NamedColor::BrightCyan => palette.ansi[14],
                NamedColor::BrightWhite => palette.ansi[15],
                NamedColor::Foreground | NamedColor::BrightForeground => palette.terminal_fg,
                NamedColor::Background => palette.terminal_bg,
                NamedColor::Cursor => palette.terminal_cursor,
                NamedColor::DimBlack => blend_hsla(palette.ansi[0], palette.terminal_bg, 0.35),
                NamedColor::DimRed => blend_hsla(palette.ansi[1], palette.terminal_bg, 0.35),
                NamedColor::DimGreen => blend_hsla(palette.ansi[2], palette.terminal_bg, 0.35),
                NamedColor::DimYellow => blend_hsla(palette.ansi[3], palette.terminal_bg, 0.35),
                NamedColor::DimBlue => blend_hsla(palette.ansi[4], palette.terminal_bg, 0.35),
                NamedColor::DimMagenta => blend_hsla(palette.ansi[5], palette.terminal_bg, 0.35),
                NamedColor::DimCyan => blend_hsla(palette.ansi[6], palette.terminal_bg, 0.35),
                NamedColor::DimWhite => blend_hsla(palette.ansi[7], palette.terminal_bg, 0.35),
                NamedColor::DimForeground => {
                    blend_hsla(palette.terminal_fg, palette.terminal_bg, 0.35)
                }
            }
        }
    }
}

fn xterm_256_color(idx: u8, palette: &ThemePalette) -> Hsla {
    if idx < 16 {
        return palette.ansi[idx as usize];
    }
    if idx < 232 {
        let n = idx - 16;
        let r_i = n / 36;
        let g_i = (n % 36) / 6;
        let b_i = n % 6;
        const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
        return vte_rgb_to_hsla(Rgb {
            r: LEVELS[r_i as usize],
            g: LEVELS[g_i as usize],
            b: LEVELS[b_i as usize],
        });
    }
    let gray = 8 + (idx - 232) * 10;
    vte_rgb_to_hsla(Rgb {
        r: gray,
        g: gray,
        b: gray,
    })
}

fn vte_rgb_to_hsla(c: Rgb) -> Hsla {
    let packed = ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32);
    rgb(packed).into()
}

fn hsla_to_vte_rgb(c: Hsla) -> Rgb {
    let r: Rgba = c.to_rgb();
    Rgb {
        r: (r.r.clamp(0.0, 1.0) * 255.0).round() as u8,
        g: (r.g.clamp(0.0, 1.0) * 255.0).round() as u8,
        b: (r.b.clamp(0.0, 1.0) * 255.0).round() as u8,
    }
}

fn blend_hsla(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let ra = a.to_rgb();
    let rb = b.to_rgb();
    let inv = 1.0 - t;
    Rgba {
        r: ra.r * inv + rb.r * t,
        g: ra.g * inv + rb.g * t,
        b: ra.b * inv + rb.b * t,
        a: ra.a * inv + rb.a * t,
    }
    .into()
}

// ============================================================================
// Keystroke, Bracketed Paste & Mouse Protocol Encoders
// ============================================================================

fn xterm_modifier_param(mods: Modifiers) -> Option<u8> {
    let mut code: u8 = 1;
    if mods.shift {
        code += 1;
    }
    if mods.alt {
        code += 2;
    }
    if mods.control {
        code += 4;
    }
    if code > 1 { Some(code) } else { None }
}

fn encode_terminal_keystroke(ks: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let mods = ks.modifiers;
    if mods.platform {
        return None;
    }

    let key = ks.key.as_str();
    let mod_param = xterm_modifier_param(mods);

    // Special / navigation / function keys.
    match key {
        "enter" => {
            if mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL) {
                if let Some(m) = mod_param {
                    return Some(format!("\x1b[13;{m}u").into_bytes());
                }
            }
            if mods.shift && !mods.control && !mods.alt {
                return Some(b"\n".to_vec());
            }
            if mods.alt && !mods.control && !mods.shift {
                return Some(b"\x1b\r".to_vec());
            }
            return Some(if mode.contains(TermMode::LINE_FEED_NEW_LINE) {
                b"\r\n".to_vec()
            } else {
                b"\r".to_vec()
            });
        }
        "backspace" => {
            if mods.alt {
                return Some(vec![0x1b, 0x7f]);
            }
            if mods.control {
                return Some(vec![0x08]);
            }
            return Some(vec![0x7f]);
        }
        "tab" => {
            return Some(if mods.shift {
                b"\x1b[Z".to_vec()
            } else {
                b"\t".to_vec()
            });
        }
        "escape" => return Some(vec![0x1b]),
        "up" | "down" | "right" | "left" => {
            if mods.alt
                && !mods.control
                && !mods.shift
                && !mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL)
            {
                match key {
                    "left" => return Some(b"\x1bb".to_vec()),
                    "right" => return Some(b"\x1bf".to_vec()),
                    _ => {}
                }
            }
            let letter = match key {
                "up" => b'A',
                "down" => b'B',
                "right" => b'C',
                _ => b'D',
            };
            if let Some(m) = mod_param {
                return Some(format!("\x1b[1;{m}{}", letter as char).into_bytes());
            }
            let prefix = if mode.contains(TermMode::APP_CURSOR) {
                b"\x1bO"
            } else {
                b"\x1b["
            };
            return Some(vec![prefix[0], prefix[1], letter]);
        }
        "home" | "end" => {
            let letter = if key == "home" { b'H' } else { b'F' };
            if let Some(m) = mod_param {
                return Some(format!("\x1b[1;{m}{}", letter as char).into_bytes());
            }
            let prefix = if mode.contains(TermMode::APP_CURSOR) {
                b"\x1bO"
            } else {
                b"\x1b["
            };
            return Some(vec![prefix[0], prefix[1], letter]);
        }
        "insert" | "delete" | "pageup" | "pagedown" => {
            if key == "delete"
                && mods.alt
                && !mods.control
                && !mods.shift
                && !mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL)
            {
                return Some(b"\x1bd".to_vec());
            }
            let num = match key {
                "insert" => 2,
                "delete" => 3,
                "pageup" => 5,
                _ => 6,
            };
            return Some(match mod_param {
                Some(m) => format!("\x1b[{num};{m}~").into_bytes(),
                None => format!("\x1b[{num}~").into_bytes(),
            });
        }
        "f1" | "f2" | "f3" | "f4" => {
            let letter = match key {
                "f1" => 'P',
                "f2" => 'Q',
                "f3" => 'R',
                _ => 'S',
            };
            return Some(match mod_param {
                Some(m) => format!("\x1b[1;{m}{letter}").into_bytes(),
                None => format!("\x1bO{letter}").into_bytes(),
            });
        }
        "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => {
            let num = match key {
                "f5" => 15,
                "f6" => 17,
                "f7" => 18,
                "f8" => 19,
                "f9" => 20,
                "f10" => 21,
                "f11" => 23,
                _ => 24,
            };
            return Some(match mod_param {
                Some(m) => format!("\x1b[{num};{m}~").into_bytes(),
                None => format!("\x1b[{num}~").into_bytes(),
            });
        }
        _ => {}
    }

    // Ctrl + key control byte mapping.
    if mods.control {
        let ctrl_byte = match key {
            "space" | "@" | "2" => Some(0x00),
            "[" | "3" => Some(0x1b),
            "\\" | "4" => Some(0x1c),
            "]" | "5" => Some(0x1d),
            "^" | "6" => Some(0x1e),
            "_" | "-" | "/" | "7" => Some(0x1f),
            "?" | "8" => Some(0x7f),
            other if other.len() == 1 => {
                let b = other.as_bytes()[0].to_ascii_lowercase();
                if b.is_ascii_lowercase() {
                    Some(b - b'a' + 1)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(byte) = ctrl_byte {
            return if mods.alt {
                Some(vec![0x1b, byte])
            } else {
                Some(vec![byte])
            };
        }
    }

    // Alt/Option + key sends Meta ESC prefix.
    if mods.alt {
        let payload = if key == "space" {
            Some(" ".to_string())
        } else if key.len() == 1 {
            if mods.shift {
                Some(key.to_ascii_uppercase())
            } else {
                Some(key.to_string())
            }
        } else {
            ks.key_char.clone()
        };
        if let Some(text) = payload {
            let mut out = Vec::with_capacity(1 + text.len());
            out.push(0x1b);
            out.extend_from_slice(text.as_bytes());
            return Some(out);
        }
    }

    // Ordinary printable text returns None so GPUI routes it through macOS IME `InputHandler`.
    None
}

fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    // Normalize CRLF/LF to CR when pasting multi-line text into terminal if needed, while
    // preserving bracketed paste verbatim with `\r` line breaks like iTerm2.
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        let mut out = Vec::with_capacity(normalized.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(normalized.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        normalized.into_bytes()
    }
}

fn mouse_button_code(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        _ => None,
    }
}

fn encode_mouse_report(
    button_code: u8,
    col: usize,
    viewport_row: usize,
    pressed: bool,
    modifiers: Modifiers,
    mode: TermMode,
) -> Vec<u8> {
    let mut cb = button_code;
    if modifiers.shift {
        cb |= 4;
    }
    if modifiers.alt {
        cb |= 8;
    }
    if modifiers.control {
        cb |= 16;
    }

    let cx = col + 1;
    let cy = viewport_row + 1;

    if mode.contains(TermMode::SGR_MOUSE) {
        let suffix = if pressed { 'M' } else { 'm' };
        format!("\x1b[<{cb};{cx};{cy}{suffix}").into_bytes()
    } else {
        // X10 / Normal mouse encoding (clamped to 223 to avoid u8 overflow).
        let enc_cb = cb.saturating_add(32);
        let enc_x = (cx.min(223) as u8).saturating_add(32);
        let enc_y = (cy.min(223) as u8).saturating_add(32);
        vec![0x1b, b'[', b'M', enc_cb, enc_x, enc_y]
    }
}

// ============================================================================
// Helpers: Row Extraction, Hyperlink Tooltips, UTF-16 Mapping, OSC 8 Scanner
// ============================================================================

fn extract_row_text_with_col_map(
    row: &alacritty_terminal::grid::Row<Cell>,
    cols: usize,
) -> (String, Vec<usize>) {
    let mut text = String::with_capacity(cols);
    let mut byte_to_col = Vec::with_capacity(cols);
    for col in 0..cols {
        let cell = &row[Column(col)];
        if cell
            .flags
            .intersects(CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let mut buf = [0u8; 4];
        let s = cell.c.encode_utf8(&mut buf);
        text.push_str(s);
        for _ in 0..s.len() {
            byte_to_col.push(col);
        }
        if let Some(zw) = cell.zerowidth() {
            for &zc in zw {
                let zs = zc.encode_utf8(&mut buf);
                text.push_str(zs);
                for _ in 0..zs.len() {
                    byte_to_col.push(col);
                }
            }
        }
    }
    (text, byte_to_col)
}

fn format_hyperlink_tooltip(target: &HyperlinkTarget, host_id: &HostId) -> String {
    match target {
        HyperlinkTarget::WebUrl(url) => format!("⌘ 点击打开链接: {url}"),
        HyperlinkTarget::File {
            path,
            line_start,
            line_end,
            col,
        } => {
            let loc = match (line_start, line_end, col) {
                (Some(s), Some(e), _) => format!("#L{s}-L{e}"),
                (Some(s), None, Some(c)) => format!(":{s}:{c}"),
                (Some(s), None, None) => format!(":{s}"),
                _ => String::new(),
            };
            let prefix = if host_id.is_ssh() {
                format!("[{}] ", host_id.display_label())
            } else {
                String::new()
            };
            format!("⌘ 点击查看 {prefix}{path}{loc}")
        }
    }
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn utf16_offset_to_byte(s: &str, utf16_offset: usize) -> usize {
    let mut seen = 0;
    for (byte_idx, ch) in s.char_indices() {
        if seen >= utf16_offset {
            return byte_idx;
        }
        seen += ch.len_utf16();
    }
    s.len()
}

/// Scans raw PTY byte chunks for OSC 8 hyperlink URIs containing `.../brain/<uuid>(/...)`,
/// handling sequences split across arbitrary chunk boundaries via `tail`.
fn scan_osc8_brain_ids(chunk: &[u8], tail: &mut Vec<u8>) -> Vec<String> {
    let combined: Vec<u8> = if tail.is_empty() {
        chunk.to_vec()
    } else {
        let mut buf = std::mem::take(tail);
        buf.extend_from_slice(chunk);
        buf
    };

    let mut found = Vec::new();
    let mut i = 0;
    let n = combined.len();

    while i + 4 <= n {
        if combined[i] == 0x1b && combined[i + 1] == b']' && combined[i + 2] == b'8' && combined[i + 3] == b';' {
            // Find second `;` separating params from URI.
            let mut semi_pos = None;
            let mut j = i + 4;
            while j < n {
                if combined[j] == b';' {
                    semi_pos = Some(j);
                    break;
                }
                if combined[j] == 0x07 || combined[j] == 0x1b {
                    break;
                }
                j += 1;
            }

            let Some(uri_start_semi) = semi_pos else {
                // Incomplete sequence near end of buffer -> preserve tail.
                if n - i <= OSC8_TAIL_CAP {
                    tail.extend_from_slice(&combined[i..]);
                }
                break;
            };

            let uri_start = uri_start_semi + 1;
            let mut k = uri_start;
            let mut terminated = None;
            while k < n {
                if combined[k] == 0x07 {
                    terminated = Some((k, k + 1));
                    break;
                }
                if combined[k] == 0x1b && k + 1 < n && combined[k + 1] == b'\\' {
                    terminated = Some((k, k + 2));
                    break;
                }
                k += 1;
            }

            if let Some((uri_end, next_i)) = terminated {
                if uri_end > uri_start {
                    if let Ok(uri) = std::str::from_utf8(&combined[uri_start..uri_end]) {
                        if let Some(id) = extract_brain_conversation_id(uri) {
                            found.push(id);
                        }
                    }
                }
                i = next_i;
                continue;
            } else {
                if n - i <= OSC8_TAIL_CAP {
                    tail.extend_from_slice(&combined[i..]);
                }
                break;
            }
        }
        i += 1;
    }

    // Preserve up to 3 trailing bytes in case `\x1b]8;` itself was split across chunks.
    if tail.is_empty() && n > 0 {
        let keep_from = n.saturating_sub(3);
        if combined[keep_from..].contains(&0x1b) {
            tail.extend_from_slice(&combined[keep_from..]);
        }
    }

    found
}

fn selection_type_for_mouse_down(modifiers: Modifiers, click_count: usize) -> SelectionType {
    if modifiers.alt {
        SelectionType::Block
    } else {
        match click_count {
            2 => SelectionType::Semantic,
            c if c >= 3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ks(key: &str, mods: Modifiers) -> Keystroke {
        Keystroke {
            modifiers: mods,
            key: key.to_string(),
            key_char: None,
        }
    }

    #[test]
    fn encodes_arrows_and_ctrl_keys_correctly() {
        let normal = TermMode::default();
        assert_eq!(
            encode_terminal_keystroke(&ks("up", Modifiers::default()), normal),
            Some(b"\x1b[A".to_vec())
        );
        let app_cursor = normal | TermMode::APP_CURSOR;
        assert_eq!(
            encode_terminal_keystroke(&ks("up", Modifiers::default()), app_cursor),
            Some(b"\x1bOA".to_vec())
        );

        let ctrl = Modifiers {
            control: true,
            ..Default::default()
        };
        assert_eq!(
            encode_terminal_keystroke(&ks("c", ctrl), normal),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_terminal_keystroke(&ks("l", ctrl), normal),
            Some(vec![0x0c])
        );
        assert_eq!(
            encode_terminal_keystroke(&ks("/", ctrl), normal),
            Some(vec![0x1f])
        );

        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            encode_terminal_keystroke(&ks("tab", shift), normal),
            Some(b"\x1b[Z".to_vec())
        );
        // Shift+Enter sends LF (\n) in standard mode and CSI u (\x1b[13;2u) in Kitty mode.
        assert_eq!(
            encode_terminal_keystroke(&ks("enter", Modifiers::default()), normal),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_terminal_keystroke(&ks("enter", shift), normal),
            Some(b"\n".to_vec())
        );
        assert_eq!(
            encode_terminal_keystroke(&ks("enter", shift), TermMode::DISAMBIGUATE_ESC_CODES),
            Some(b"\x1b[13;2u".to_vec())
        );
        // Option+Left / Option+Right send Meta b/f for macOS zsh/bash word navigation.
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            encode_terminal_keystroke(&ks("left", alt), normal),
            Some(b"\x1bb".to_vec())
        );
        assert_eq!(
            encode_terminal_keystroke(&ks("right", alt), normal),
            Some(b"\x1bf".to_vec())
        );
        // Plain printable char returns None so IME receives it.
        assert_eq!(
            encode_terminal_keystroke(&ks("a", Modifiers::default()), normal),
            None
        );
    }

    #[test]
    fn encodes_bracketed_paste_and_sgr_mouse() {
        assert_eq!(
            encode_paste("echo hi\n", true),
            b"\x1b[200~echo hi\r\x1b[201~".to_vec()
        );
        assert_eq!(encode_paste("echo hi\n", false), b"echo hi\r".to_vec());

        let sgr = TermMode::SGR_MOUSE | TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            encode_mouse_report(0, 9, 4, true, Modifiers::default(), sgr),
            b"\x1b[<0;10;5M".to_vec()
        );
        assert_eq!(
            encode_mouse_report(0, 9, 4, false, Modifiers::default(), sgr),
            b"\x1b[<0;10;5m".to_vec()
        );
    }

    #[test]
    fn scans_osc8_brain_ids_across_split_chunks() {
        let mut tail = Vec::new();
        let part1 = b"hello \x1b]8;;file:///Users/me/.gemini/antigravity-cli/brain/7903e226-416d";
        let part2 = b"-40f1-b5fe-58ac47655576/plan.md\x1b\\plan.md\x1b]8;;\x1b\\ done";

        let r1 = scan_osc8_brain_ids(part1, &mut tail);
        assert!(r1.is_empty());
        assert!(!tail.is_empty());

        let r2 = scan_osc8_brain_ids(part2, &mut tail);
        assert_eq!(r2, vec!["7903e226-416d-40f1-b5fe-58ac47655576".to_string()]);
    }

    #[test]
    fn utf16_offset_conversion_handles_cjk_and_emoji() {
        let s = "你好🦀a";
        // 你(1) 好(1) 🦀(2) a(1) => total 5 utf-16 units
        assert_eq!(utf16_len(s), 5);
        assert_eq!(utf16_offset_to_byte(s, 0), 0);
        assert_eq!(utf16_offset_to_byte(s, 1), 3);
        assert_eq!(utf16_offset_to_byte(s, 2), 6);
        assert_eq!(utf16_offset_to_byte(s, 4), 10);
        assert_eq!(utf16_offset_to_byte(s, 5), 11);
    }

    #[test]
    fn cjk_wide_chars_and_osc8_hyperlinks_map_to_exact_grid_columns() {
        let proxy = TermEventProxy::default();
        let mut term = Term::new(AlacrittyConfig::default(), &TermSize::new(40, 5), proxy);
        let mut parser: AnsiProcessor = AnsiProcessor::new();

        // Write CJK double-width chars followed by an OSC 8 hyperlink with Truecolor SGR.
        let seq = concat!(
            "你好 ",
            "\x1b[38;2;82;139;255m",
            "\x1b]8;;file:///repo/src/main.rs#L10-L20\x1b\\",
            "main.rs",
            "\x1b]8;;\x1b\\",
            "\x1b[0m"
        );
        parser.advance(&mut term, seq.as_bytes());

        let row = &term.grid()[Line(0)];
        // 你 occupies cols 0..1, 好 occupies cols 2..3, space is col 4, 'm' starts at col 5.
        assert!(row[Column(0)].flags.contains(CellFlags::WIDE_CHAR));
        assert!(row[Column(1)].flags.contains(CellFlags::WIDE_CHAR_SPACER));
        assert_eq!(row[Column(5)].c, 'm');
        assert_eq!(
            row[Column(5)].fg,
            AnsiColor::Spec(Rgb {
                r: 82,
                g: 139,
                b: 255
            })
        );
        let link = row[Column(5)].hyperlink().expect("OSC 8 hyperlink attached");
        assert_eq!(link.uri(), "file:///repo/src/main.rs#L10-L20");

        let (text, byte_to_col) = extract_row_text_with_col_map(row, 40);
        assert!(text.starts_with("你好 main.rs"));
        let m_byte = text.find("main.rs").unwrap();
        assert_eq!(byte_to_col[m_byte], 5);
    }

    #[test]
    fn resolves_truecolor_256_and_inverse_colors() {
        let palette = ThemePalette::dark();
        let colors = alacritty_terminal::term::color::Colors::default();

        let mut cell = Cell {
            fg: AnsiColor::Spec(Rgb {
                r: 0x12,
                g: 0x34,
                b: 0x56,
            }),
            bg: AnsiColor::Indexed(196), // bright red in 6x6x6 cube
            ..Cell::default()
        };
        let (fg, bg) = resolve_cell_colors(&cell, &colors, &palette);
        assert_eq!(hsla_to_vte_rgb(fg), Rgb { r: 0x12, g: 0x34, b: 0x56 });
        assert_eq!(hsla_to_vte_rgb(bg), Rgb { r: 255, g: 0, b: 0 });

        cell.flags.insert(CellFlags::INVERSE);
        let (inv_fg, inv_bg) = resolve_cell_colors(&cell, &colors, &palette);
        assert_eq!(hsla_to_vte_rgb(inv_fg), Rgb { r: 255, g: 0, b: 0 });
        assert_eq!(hsla_to_vte_rgb(inv_bg), Rgb { r: 0x12, g: 0x34, b: 0x56 });
    }

    #[test]
    fn cell_metrics_default_for_clamps_font_size_and_line_height() {
        let low_cfg = TerminalConfig {
            font_family: "Menlo".to_string(),
            font_size: 4.0,
            line_height: 0.5,
            ligatures: true,
            scrollback_lines: 1000,
        };
        let low_metrics = CellMetrics::default_for(&low_cfg);
        assert_eq!(low_metrics.font_size, 10.0);
        assert!(low_metrics.cell_height >= 12.0);

        let high_cfg = TerminalConfig {
            font_family: "Menlo".to_string(),
            font_size: 40.0,
            line_height: 4.0,
            ligatures: true,
            scrollback_lines: 1000,
        };
        let high_metrics = CellMetrics::default_for(&high_cfg);
        assert_eq!(high_metrics.font_size, 24.0);
        assert_eq!(high_metrics.cell_height, 60.0);
    }

    #[test]
    fn selection_type_for_mouse_down_uses_block_with_option() {
        let plain = Modifiers::default();
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        let alt_shift = Modifiers {
            alt: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            selection_type_for_mouse_down(plain, 1),
            SelectionType::Simple
        );
        assert_eq!(
            selection_type_for_mouse_down(plain, 2),
            SelectionType::Semantic
        );
        assert_eq!(
            selection_type_for_mouse_down(plain, 3),
            SelectionType::Lines
        );
        assert_eq!(selection_type_for_mouse_down(alt, 1), SelectionType::Block);
        assert_eq!(selection_type_for_mouse_down(alt, 2), SelectionType::Block);
        assert_eq!(
            selection_type_for_mouse_down(alt_shift, 1),
            SelectionType::Block
        );
    }

    #[test]
    fn block_selection_extracts_rectangular_column_slice() {
        let mut term = Term::new(
            AlacrittyConfig::default(),
            &TermSize::new(40, 6),
            TermEventProxy::default(),
        );
        let mut parser: AnsiProcessor = AnsiProcessor::new();
        parser.advance(
            &mut term,
            b"  | fn main() {\r\n  |     let x = 1;\r\n  |     println!(\"{x}\");\r\n  | }",
        );

        let mut sel = Selection::new(
            SelectionType::Block,
            TermPoint::new(Line(0), Column(4)),
            Side::Left,
        );
        sel.update(TermPoint::new(Line(3), Column(25)), Side::Right);
        term.selection = Some(sel);

        let copied = term.selection_to_string().unwrap_or_default();
        assert_eq!(
            copied,
            "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}"
        );
    }
}
