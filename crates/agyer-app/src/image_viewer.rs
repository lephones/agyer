use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use gpui::{
    div, img, px, AnyElement, Context, CursorStyle, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ObjectFit, ParentElement, Render, RenderImage,
    ScrollHandle, ScrollWheelEvent, StatefulInteractiveElement, Styled, StyledImage, Window,
};
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::{AnimationDecoder, DynamicImage, Frame, ImageBuffer, ImageFormat, Rgba};

use crate::app_types::TokioRuntimeGlobal;
use crate::code_viewer::{format_byte_size, ViewerActionCallback};
use crate::theme::ThemePalette;

const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 8.0;
const ZOOM_STEP: f32 = 1.25;

#[derive(Debug, Clone)]
pub enum ImageViewerState {
    Loading,
    Loaded {
        byte_len: usize,
        width: Option<u32>,
        height: Option<u32>,
    },
    Error(String),
}

/// Optional callback wrapping GPUI's SVG rasterizer so `decode_image_bytes` stays
/// unit-testable without constructing a live GPUI `App`.
pub(crate) type SvgRasterizer =
    Box<dyn FnOnce(&[u8]) -> Result<Arc<RenderImage>, String> + Send + 'static>;

/// Decoded image payload shared by `ImageViewerView` and `MarkdownViewerView`.
#[derive(Clone)]
pub(crate) struct DecodedImage {
    pub render_image: Option<Arc<RenderImage>>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub format_label: &'static str,
    pub frame_count: usize,
    pub svg_viewbox: Option<String>,
    pub svg_snippet: Option<String>,
}

/// Read-only image viewer with zoom and fit-to-window support (GEMINI.md §8.1).
pub struct ImageViewerView {
    path: String,
    state: ImageViewerState,
    decoded: Option<DecodedImage>,
    zoom: f32,
    fit_to_window: bool,
    palette: ThemePalette,
    load_generation: u64,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    on_reload: Option<ViewerActionCallback>,
}

impl ImageViewerView {
    pub fn new(path: impl Into<String>, palette: ThemePalette, cx: &mut Context<Self>) -> Self {
        Self {
            path: path.into(),
            state: ImageViewerState::Loading,
            decoded: None,
            zoom: 1.0,
            fit_to_window: true,
            palette,
            load_generation: 0,
            scroll_handle: ScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            on_reload: None,
        }
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &str {
        &self.path
    }

    #[allow(dead_code)]
    pub fn state(&self) -> &ImageViewerState {
        &self.state
    }

    #[allow(dead_code)]
    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    #[allow(dead_code)]
    pub fn fit_to_window(&self) -> bool {
        self.fit_to_window
    }

    pub fn set_palette(&mut self, palette: ThemePalette, cx: &mut Context<Self>) {
        self.palette = palette;
        cx.notify();
    }

    pub fn set_loading(&mut self, cx: &mut Context<Self>) {
        self.load_generation = self.load_generation.wrapping_add(1);
        self.state = ImageViewerState::Loading;
        self.decoded = None;
        cx.notify();
    }

    pub fn set_on_reload(&mut self, cb: ViewerActionCallback) {
        self.on_reload = Some(cb);
    }

    pub fn set_image_bytes(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        self.load_generation = self.load_generation.wrapping_add(1);
        let gen = self.load_generation;
        let byte_len = bytes.len();
        let path = self.path.clone();

        if bytes.is_empty() {
            self.decoded = None;
            self.state = ImageViewerState::Error("图片文件为空（0 bytes）".to_string());
            cx.notify();
            return;
        }

        let svg_renderer = cx.svg_renderer();
        let rasterizer: SvgRasterizer = Box::new(move |svg_bytes: &[u8]| {
            let gpui_img = gpui::Image::from_bytes(gpui::ImageFormat::Svg, svg_bytes.to_vec());
            gpui_img
                .to_image_data(svg_renderer)
                .map_err(|err| err.to_string())
        });

        let tokio_handle = cx
            .try_global::<TokioRuntimeGlobal>()
            .map(|g| g.handle.clone());

        cx.spawn(async move |weak, cx| {
            let result = if let Some(handle) = tokio_handle {
                match handle
                    .spawn_blocking(move || decode_image_bytes(&path, &bytes, Some(rasterizer)))
                    .await
                {
                    Ok(res) => res,
                    Err(err) => Err(format!("后台解码任务中止: {err}")),
                }
            } else {
                cx.background_executor()
                    .spawn(async move { decode_image_bytes(&path, &bytes, Some(rasterizer)) })
                    .await
            };

            let _ = weak.update(cx, |this, cx| {
                if this.load_generation != gen {
                    return;
                }
                match result {
                    Ok(decoded) => {
                        this.state = ImageViewerState::Loaded {
                            byte_len,
                            width: decoded.width,
                            height: decoded.height,
                        };
                        this.decoded = Some(decoded);
                    }
                    Err(err) => {
                        this.decoded = None;
                        this.state = ImageViewerState::Error(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn set_error(&mut self, err: impl Into<String>, cx: &mut Context<Self>) {
        self.load_generation = self.load_generation.wrapping_add(1);
        self.decoded = None;
        self.state = ImageViewerState::Error(err.into());
        cx.notify();
    }

    pub fn zoom_in(&mut self, cx: &mut Context<Self>) {
        self.fit_to_window = false;
        self.zoom = clamp_zoom(self.zoom * ZOOM_STEP);
        cx.notify();
    }

    pub fn zoom_out(&mut self, cx: &mut Context<Self>) {
        self.fit_to_window = false;
        self.zoom = clamp_zoom(self.zoom / ZOOM_STEP);
        cx.notify();
    }

    pub fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        self.fit_to_window = false;
        self.zoom = 1.0;
        cx.notify();
    }

    pub fn set_fit_to_window(&mut self, fit: bool, cx: &mut Context<Self>) {
        self.fit_to_window = fit;
        if fit {
            self.zoom = 1.0;
        }
        cx.notify();
    }

    pub fn toggle_fit_to_window(&mut self, cx: &mut Context<Self>) {
        self.set_fit_to_window(!self.fit_to_window, cx);
    }

    fn apply_wheel_zoom(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let pixel_delta = event.delta.pixel_delta(px(24.0));
        let dy: f32 = pixel_delta.y.into();
        if dy.abs() < 0.01 {
            return;
        }
        // Smooth multiplicative factor clamped per event for both trackpad and discrete wheel.
        let factor = (1.0 + dy * 0.0045).clamp(0.80, 1.25);
        self.fit_to_window = false;
        self.zoom = clamp_zoom(self.zoom * factor);
        cx.notify();
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        if mods.control || mods.alt {
            return;
        }
        match key {
            "+" | "=" => self.zoom_in(cx),
            "-" | "_" => self.zoom_out(cx),
            "0" => self.reset_zoom(cx),
            "f" if !mods.platform => self.toggle_fit_to_window(cx),
            _ => {}
        }
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let (dir_part, file_name) = split_path_breadcrumb(&self.path);

        let (dim_text, size_text, format_badge) = match &self.state {
            ImageViewerState::Loading => (None, Some("加载中...".to_string()), None),
            ImageViewerState::Loaded {
                byte_len,
                width,
                height,
            } => {
                let dims = match (width, height) {
                    (Some(w), Some(h)) => Some(format!("{w} × {h}")),
                    _ => None,
                };
                let badge = self.decoded.as_ref().map(|d| {
                    if d.frame_count > 1 {
                        format!("{} · {} 帧", d.format_label, d.frame_count)
                    } else {
                        d.format_label.to_string()
                    }
                });
                (dims, Some(format_byte_size(*byte_len as u64)), badge)
            }
            ImageViewerState::Error(_) => (None, None, Some("错误".to_string())),
        };

        let zoom_label = if self.fit_to_window {
            "自适应".to_string()
        } else {
            format!("{:.0}%", self.zoom * 100.0)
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

        let mut meta = div().flex().items_center().gap(px(6.0)).flex_shrink_0();
        if let Some(badge) = format_badge {
            meta = meta.child(
                div()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(palette.surface_bg)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .text_xs()
                    .text_color(palette.text_secondary)
                    .child(badge),
            );
        }
        if let Some(dims) = dim_text {
            meta = meta.child(
                div()
                    .text_xs()
                    .text_color(palette.text_secondary)
                    .child(dims),
            );
        }
        if let Some(sz) = size_text {
            meta = meta.child(div().text_xs().text_color(palette.text_muted).child(sz));
        }

        let is_fit = self.fit_to_window;
        let is_actual = !self.fit_to_window && (self.zoom - 1.0).abs() < 0.005;

        let mut controls = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .flex_shrink_0()
            .child(
                div()
                    .id("img-zoom-out")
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
                        cx.listener(|this, _, _, cx| this.zoom_out(cx)),
                    )
                    .child("−"),
            )
            .child(
                div()
                    .min_w(px(52.0))
                    .px(px(6.0))
                    .py(px(3.0))
                    .flex()
                    .justify_center()
                    .text_xs()
                    .text_color(palette.text_secondary)
                    .child(zoom_label),
            )
            .child(
                div()
                    .id("img-zoom-in")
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
                        cx.listener(|this, _, _, cx| this.zoom_in(cx)),
                    )
                    .child("+"),
            )
            .child(
                div()
                    .id("img-zoom-100")
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .bg(if is_actual {
                        palette.accent_soft_bg
                    } else {
                        palette.surface_bg
                    })
                    .hover(move |s| s.bg(palette.surface_hover_bg))
                    .border_1()
                    .border_color(if is_actual {
                        palette.accent
                    } else {
                        palette.border_subtle
                    })
                    .cursor(CursorStyle::PointingHand)
                    .text_xs()
                    .text_color(if is_actual {
                        palette.accent
                    } else {
                        palette.text_primary
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.reset_zoom(cx)),
                    )
                    .child("100%"),
            )
            .child(
                div()
                    .id("img-zoom-fit")
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .bg(if is_fit {
                        palette.accent_soft_bg
                    } else {
                        palette.surface_bg
                    })
                    .hover(move |s| s.bg(palette.surface_hover_bg))
                    .border_1()
                    .border_color(if is_fit {
                        palette.accent
                    } else {
                        palette.border_subtle
                    })
                    .cursor(CursorStyle::PointingHand)
                    .text_xs()
                    .text_color(if is_fit {
                        palette.accent
                    } else {
                        palette.text_primary
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.toggle_fit_to_window(cx)),
                    )
                    .child("自适应"),
            );

        if let Some(on_reload) = self.on_reload.clone() {
            controls = controls.child(
                div()
                    .id("img-reload-btn")
                    .ml(px(4.0))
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
                        on_reload(window, cx);
                    })
                    .child("刷新"),
            );
        }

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
            .child(meta)
            .child(controls)
    }

    fn render_canvas(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let canvas_bg = palette.sidebar_secondary_bg;

        match &self.state {
            ImageViewerState::Loading => div()
                .flex_1()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(canvas_bg)
                .child(
                    div()
                        .px(px(16.0))
                        .py(px(10.0))
                        .rounded(px(8.0))
                        .bg(palette.surface_bg)
                        .border_1()
                        .border_color(palette.border)
                        .text_sm()
                        .text_color(palette.text_secondary)
                        .child("正在加载并解码图片..."),
                )
                .into_any_element(),
            ImageViewerState::Error(err) => div()
                .flex_1()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p(px(24.0))
                .bg(canvas_bg)
                .child(
                    div()
                        .max_w(px(480.0))
                        .p(px(20.0))
                        .rounded(px(10.0))
                        .bg(palette.surface_bg)
                        .border_1()
                        .border_color(palette.border)
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_sm()
                                .text_color(palette.danger_fg)
                                .child("图片加载或解码失败"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette.text_secondary)
                                .child(err.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette.text_muted)
                                .child(self.path.clone()),
                        ),
                )
                .into_any_element(),
            ImageViewerState::Loaded {
                byte_len,
                width,
                height,
            } => {
                if let Some(render_img) = self
                    .decoded
                    .as_ref()
                    .and_then(|d| d.render_image.clone())
                {
                    let natural_w = width.unwrap_or_else(|| render_img.size(0).width.0.max(1) as u32) as f32;
                    let natural_h = height.unwrap_or_else(|| render_img.size(0).height.0.max(1) as u32) as f32;

                    if self.fit_to_window {
                        div()
                            .id("img-canvas-fit")
                            .flex_1()
                            .size_full()
                            .overflow_hidden()
                            .p(px(20.0))
                            .bg(canvas_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                                this.apply_wheel_zoom(event, cx);
                            }))
                            .child(
                                img(render_img)
                                    .max_w_full()
                                    .max_h_full()
                                    .object_fit(ObjectFit::Contain),
                            )
                            .into_any_element()
                    } else {
                        let scaled_w = (natural_w * self.zoom).max(8.0);
                        let scaled_h = (natural_h * self.zoom).max(8.0);
                        div()
                            .id("img-canvas-scroll")
                            .flex_1()
                            .size_full()
                            .overflow_scroll()
                            .track_scroll(&self.scroll_handle)
                            .bg(canvas_bg)
                            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                                this.apply_wheel_zoom(event, cx);
                            }))
                            .child(
                                div()
                                    .min_w_full()
                                    .min_h_full()
                                    .p(px(24.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        div()
                                            .border_1()
                                            .border_color(palette.border)
                                            .rounded(px(4.0))
                                            .overflow_hidden()
                                            .child(
                                                img(render_img)
                                                    .w(px(scaled_w))
                                                    .h(px(scaled_h))
                                                    .object_fit(ObjectFit::Contain),
                                            ),
                                    ),
                            )
                            .into_any_element()
                    }
                } else {
                    // Clean SVG vector metadata fallback when rasterization is unavailable or failed.
                    let viewbox = self
                        .decoded
                        .as_ref()
                        .and_then(|d| d.svg_viewbox.clone())
                        .unwrap_or_else(|| "未指定".to_string());
                    let dims = match (width, height) {
                        (Some(w), Some(h)) => format!("{w} × {h}"),
                        _ => "自适应矢量尺寸".to_string(),
                    };
                    let snippet = self
                        .decoded
                        .as_ref()
                        .and_then(|d| d.svg_snippet.clone())
                        .unwrap_or_default();

                    let mut card = div()
                        .max_w(px(560.0))
                        .w_full()
                        .p(px(20.0))
                        .rounded(px(10.0))
                        .bg(palette.surface_bg)
                        .border_1()
                        .border_color(palette.border)
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(palette.accent_soft_bg)
                                        .text_xs()
                                        .text_color(palette.accent)
                                        .child("SVG 矢量图"),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(palette.text_primary)
                                        .child("SVG 矢量元信息预览"),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette.text_secondary)
                                .child(format!(
                                    "尺寸: {dims} · viewBox: {viewbox} · 大小: {}",
                                    format_byte_size(*byte_len as u64)
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette.text_muted)
                                .child(self.path.clone()),
                        );

                    if !snippet.is_empty() {
                        card = card.child(
                            div()
                                .p(px(10.0))
                                .rounded(px(6.0))
                                .bg(palette.window_bg)
                                .border_1()
                                .border_color(palette.border_subtle)
                                .text_xs()
                                .text_color(palette.text_secondary)
                                .child(snippet),
                        );
                    }

                    div()
                        .flex_1()
                        .size_full()
                        .p(px(24.0))
                        .bg(canvas_bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(card)
                        .into_any_element()
                }
            }
        }
    }
}

impl Focusable for ImageViewerView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ImageViewerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("image-viewer-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.handle_key_down(event, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(self.palette.window_bg)
            .text_color(self.palette.text_primary)
            .child(self.render_toolbar(cx))
            .child(self.render_canvas(cx))
    }
}

fn clamp_zoom(zoom: f32) -> f32 {
    if !zoom.is_finite() {
        1.0
    } else {
        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    }
}

pub(crate) fn split_path_breadcrumb(path: &str) -> (String, String) {
    let p = Path::new(path);
    let file_name = p
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string();
    let dir_part = p
        .parent()
        .and_then(|d| d.to_str())
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.ends_with('/') {
                s.to_string()
            } else {
                format!("{s}/")
            }
        })
        .unwrap_or_default();
    (dir_part, file_name)
}

pub(crate) fn is_svg_bytes_or_path(path: &str, bytes: &[u8]) -> bool {
    let ext_svg = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("svg"))
        .unwrap_or(false);
    if ext_svg {
        return true;
    }
    let head = std::str::from_utf8(&bytes[..bytes.len().min(512)]).unwrap_or("");
    let trimmed = head.trim_start();
    trimmed.starts_with("<svg") || (trimmed.starts_with("<?xml") && trimmed.contains("<svg"))
}

/// Converts premultiplied RGBA pixels (produced by `resvg`/`tiny_skia` via GPUI `Image::to_image_data`
/// for SVGs) into straight BGRA pixels expected by GPUI Metal textures.
fn convert_premultiplied_rgba_to_bgra(bytes: &mut [u8]) {
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        let alpha = pixel[3];
        if alpha > 0 && alpha < 255 {
            let a = alpha as f32 / 255.0;
            pixel[0] = ((pixel[0] as f32 / a).round().clamp(0.0, 255.0)) as u8;
            pixel[1] = ((pixel[1] as f32 / a).round().clamp(0.0, 255.0)) as u8;
            pixel[2] = ((pixel[2] as f32 / a).round().clamp(0.0, 255.0)) as u8;
        }
    }
}

/// Converts straight RGBA image bytes in-place to BGRA format expected by `gpui::RenderImage`.
pub(crate) fn swap_rgba_to_bgra_in_place(bytes: &mut [u8]) {
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
}

/// Decodes raster image formats (PNG, JPEG, GIF, WebP, BMP, TIFF) or SVG into a GPUI `RenderImage`
/// with BGRA channel ordering (required by `gpui 0.2.2` Metal textures).
pub(crate) fn decode_image_bytes(
    path: &str,
    bytes: &[u8],
    svg_rasterizer: Option<SvgRasterizer>,
) -> Result<DecodedImage, String> {
    if bytes.is_empty() {
        return Err("图片内容为空".to_string());
    }

    if is_svg_bytes_or_path(path, bytes) {
        let (svg_w, svg_h, viewbox) = parse_svg_metadata(bytes);
        let snippet = std::str::from_utf8(&bytes[..bytes.len().min(480)])
            .ok()
            .map(|s| s.trim().to_string());

        let render_image = svg_rasterizer.and_then(|rasterize| {
            let raw = rasterize(bytes).ok()?;
            let size = raw.size(0);
            let w = size.width.0.max(0) as u32;
            let h = size.height.0.max(0) as u32;
            let raw_bytes = raw.as_bytes(0)?;
            if w == 0 || h == 0 || raw_bytes.len() != (w as usize) * (h as usize) * 4 {
                return None;
            }
            let mut fixed = raw_bytes.to_vec();
            convert_premultiplied_rgba_to_bgra(&mut fixed);
            let buffer = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(w, h, fixed)?;
            Some(Arc::new(RenderImage::new(vec![Frame::new(buffer)])))
        });

        let (final_w, final_h) = match (&render_image, svg_w, svg_h) {
            (_, Some(w), Some(h)) => (Some(w), Some(h)),
            (Some(img), _, _) => {
                let sz = img.size(0);
                (Some(sz.width.0.max(1) as u32), Some(sz.height.0.max(1) as u32))
            }
            _ => (svg_w, svg_h),
        };

        return Ok(DecodedImage {
            render_image,
            width: final_w,
            height: final_h,
            format_label: "SVG",
            frame_count: 1,
            svg_viewbox: viewbox,
            svg_snippet: snippet,
        });
    }

    let format = image::guess_format(bytes)
        .or_else(|_| ImageFormat::from_path(path))
        .map_err(|err| format!("无法识别图片格式: {err}"))?;

    let format_label = match format {
        ImageFormat::Png => "PNG",
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Gif => "GIF",
        ImageFormat::WebP => "WebP",
        ImageFormat::Bmp => "BMP",
        ImageFormat::Tiff => "TIFF",
        ImageFormat::Ico => "ICO",
        _ => "IMAGE",
    };

    let frames: Vec<Frame> = match format {
        ImageFormat::Gif => {
            let decoder = GifDecoder::new(Cursor::new(bytes))
                .map_err(|err| format!("GIF 解码失败: {err}"))?;
            let mut decoded_frames = Vec::new();
            for frame_res in decoder.into_frames() {
                let mut frame = frame_res.map_err(|err| format!("GIF 帧解码失败: {err}"))?;
                swap_rgba_to_bgra_in_place(frame.buffer_mut().as_mut());
                decoded_frames.push(frame);
            }
            if decoded_frames.is_empty() {
                return Err("GIF 不包含任何有效帧".to_string());
            }
            decoded_frames
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(Cursor::new(bytes))
                .map_err(|err| format!("WebP 解码失败: {err}"))?;
            if decoder.has_animation() {
                let _ = decoder.set_background_color(Rgba([0, 0, 0, 0]));
                let mut decoded_frames = Vec::new();
                for frame_res in decoder.into_frames() {
                    let mut frame = frame_res.map_err(|err| format!("WebP 帧解码失败: {err}"))?;
                    swap_rgba_to_bgra_in_place(frame.buffer_mut().as_mut());
                    decoded_frames.push(frame);
                }
                if decoded_frames.is_empty() {
                    return Err("WebP 动画不包含有效帧".to_string());
                }
                decoded_frames
            } else {
                let mut rgba = DynamicImage::from_decoder(decoder)
                    .map_err(|err| format!("WebP 解码失败: {err}"))?
                    .into_rgba8();
                swap_rgba_to_bgra_in_place(rgba.as_mut());
                vec![Frame::new(rgba)]
            }
        }
        _ => {
            let mut rgba = image::load_from_memory_with_format(bytes, format)
                .map_err(|err| format!("{format_label} 解码失败: {err}"))?
                .into_rgba8();
            swap_rgba_to_bgra_in_place(rgba.as_mut());
            vec![Frame::new(rgba)]
        }
    };

    let (width, height) = frames[0].buffer().dimensions();
    let frame_count = frames.len();
    let render_image = Arc::new(RenderImage::new(frames));

    Ok(DecodedImage {
        render_image: Some(render_image),
        width: Some(width),
        height: Some(height),
        format_label,
        frame_count,
        svg_viewbox: None,
        svg_snippet: None,
    })
}

fn parse_svg_metadata(bytes: &[u8]) -> (Option<u32>, Option<u32>, Option<String>) {
    let text = std::str::from_utf8(&bytes[..bytes.len().min(4096)]).unwrap_or("");
    let svg_tag = text
        .find("<svg")
        .and_then(|start| text[start..].find('>').map(|end| &text[start..=start + end]))
        .unwrap_or("");

    let width = extract_xml_attr(svg_tag, "width").and_then(parse_svg_length_px);
    let height = extract_xml_attr(svg_tag, "height").and_then(parse_svg_length_px);
    let viewbox = extract_xml_attr(svg_tag, "viewBox").map(str::to_string);

    if (width.is_none() || height.is_none()) && viewbox.is_some() {
        let nums: Vec<f32> = viewbox
            .as_deref()
            .unwrap_or("")
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<f32>().ok())
            .collect();
        if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
            return (
                width.or(Some(nums[2].round() as u32)),
                height.or(Some(nums[3].round() as u32)),
                viewbox,
            );
        }
    }

    (width, height, viewbox)
}

fn extract_xml_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    for quote in ['"', '\''] {
        let pattern = format!("{name}={quote}");
        if let Some(pos) = tag.find(&pattern) {
            let rest = &tag[pos + pattern.len()..];
            if let Some(end) = rest.find(quote) {
                return Some(&rest[..end]);
            }
        }
    }
    None
}

fn parse_svg_length_px(raw: &str) -> Option<u32> {
    let trimmed = raw.trim().trim_end_matches("px").trim();
    if trimmed.ends_with('%') {
        return None;
    }
    let val = trimmed.parse::<f32>().ok()?;
    if val > 0.0 && val.is_finite() {
        Some(val.round() as u32)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_tiny_png(r: u8, g: u8, b: u8, a: u8) -> Vec<u8> {
        let img = ImageBuffer::from_pixel(3, 2, Rgba([r, g, b, a]));
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, ImageFormat::Png)
            .expect("encode png");
        cursor.into_inner()
    }

    #[test]
    fn decodes_png_into_bgra_render_image_without_swapping_channels() {
        // Pure red (R=220, G=40, B=15, A=255) must become BGRA [15, 40, 220, 255].
        let bytes = encode_tiny_png(220, 40, 15, 255);
        let decoded = decode_image_bytes("sample.png", &bytes, None).expect("decode png");
        assert_eq!(decoded.width, Some(3));
        assert_eq!(decoded.height, Some(2));
        assert_eq!(decoded.format_label, "PNG");
        assert_eq!(decoded.frame_count, 1);

        let render_img = decoded.render_image.expect("render image");
        let raw = render_img.as_bytes(0).expect("frame 0 bytes");
        assert_eq!(&raw[0..4], &[15, 40, 220, 255]);
    }

    #[test]
    fn svg_parses_dimensions_and_falls_back_gracefully_without_rasterizer() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 240 120"><rect width="240" height="120"/></svg>"#;
        let decoded = decode_image_bytes("diagram.svg", svg, None).expect("svg fallback");
        assert_eq!(decoded.format_label, "SVG");
        assert_eq!(decoded.width, Some(240));
        assert_eq!(decoded.height, Some(120));
        assert_eq!(decoded.svg_viewbox.as_deref(), Some("0 0 240 120"));
        assert!(decoded.render_image.is_none());
    }

    #[test]
    fn rejects_corrupted_non_image_bytes() {
        let err = decode_image_bytes("broken.png", b"not an image at all", None);
        assert!(err.is_err());
    }
}
